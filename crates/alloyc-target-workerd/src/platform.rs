//! Cloudflare Workers platform intrinsics & binding hot-path lowering primitives.
//!
//! 100% framework-agnostic (zero references to third-party frameworks). Models native
//! `workerd` runtime APIs:
//! - `crypto.DigestStream` for O(1)-memory streaming digests (protecting the 128 MiB isolate cap)
//! - `HTMLRewriter` single-pass native Rust (`lol-html`) streaming HTML transforms
//! - `caches.default` read-through with non-blocking `ctx.waitUntil(caches.default.put(...))`
//! - `ctx.waitUntil` & `ctx.passThroughOnException` execution-context helpers
//! - Workers KV typed reads (`kv.get(k, "json" | "arrayBuffer" | "stream")`), D1 `db.batch([...])`,
//!   R2 zero-copy streaming responses (`obj.writeHttpMetadata`), and Durable Object stub lookup.

use alloyc_air::CryptoHashAlgorithm;
use alloyc_codegen_js::{js_arg_expr, js_string_literal};

/// Spec for streaming O(1)-memory hashing via Cloudflare Workers' native `crypto.DigestStream`.
///
/// Use for large or unbounded `ReadableStream` bodies to avoid buffering into the 128 MiB
/// isolate heap; for in-memory buffers (< 1 MiB), `crypto.subtle.digest` is 2.2x–6.4x faster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingDigestSpec {
    pub algorithm: CryptoHashAlgorithm,
    pub readable_stream_js: String,
}

/// A single CSS selector -> handler registration on `HTMLRewriter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlRewriterRule {
    pub selector: String,
    pub handler_js: String,
}

/// Spec for a single-pass streaming `HTMLRewriter` response transformation (backed by `lol-html`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlRewriterSpec {
    pub rules: Vec<HtmlRewriterRule>,
    pub document_handler_js: Option<String>,
    pub response_js: String,
}

/// Spec for a non-blocking edge cache read-through using `caches.default` and `ctx.waitUntil`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeCacheSpec {
    pub cache_key_js: String,
    pub ctx_js: String,
    pub compute_response_js: String,
}

/// Spec for `ctx.waitUntil(promise)` background work scheduling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitUntilSpec {
    pub ctx_js: String,
    pub promise_js: String,
}

/// Workers KV native read format avoiding double UTF-8 -> V8 string -> parse crossings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvReadType {
    Text,
    Json,
    ArrayBuffer,
    Stream,
}

impl KvReadType {
    pub const fn as_js_type(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::ArrayBuffer => "arrayBuffer",
            Self::Stream => "stream",
        }
    }
}

/// Spec for a typed Workers KV `get` call with optional edge `cacheTtl` (seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvGetSpec {
    pub binding_js: String,
    pub key_js: String,
    pub read_type: KvReadType,
    pub cache_ttl_secs: Option<u32>,
}

/// Spec for batching independent D1 prepared statements into one `db.batch([...])` round-trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1BatchSpec {
    pub binding_js: String,
    pub statements_js: Vec<String>,
}

/// Spec for streaming an R2 object directly into a `Response` without buffering into V8 heap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2StreamResponseSpec {
    pub object_js: String,
    pub not_found_js: String,
}

/// Strategy for resolving a Durable Object stub from a namespace binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableObjectIdSource {
    /// Resolve by deterministic string name via `ns.idFromName(name)` (or `ns.getByName(name)`).
    Name(String),
    /// Resolve by serialized hex ID via `ns.idFromString(id)`.
    IdString(String),
}

/// Spec for resolving a Durable Object stub from `env.<NAMESPACE>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableObjectStubSpec {
    pub namespace_js: String,
    pub id_source: DurableObjectIdSource,
}

/// Emit an async IIFE hashing `spec.readable_stream_js` in O(1) memory via `crypto.DigestStream`.
pub fn emit_streaming_digest(spec: &StreamingDigestSpec) -> String {
    let alg = js_string_literal(spec.algorithm.as_web_crypto_name());
    let stream = js_arg_expr(&spec.readable_stream_js);
    format!(
        "(async()=>{{const __ds=new crypto.DigestStream({alg});await ({stream}).pipeTo(__ds);return __ds.digest}})()"
    )
}

/// Emit a single-pass streaming `new HTMLRewriter()...transform(resp)` expression.
pub fn emit_html_rewriter(spec: &HtmlRewriterSpec) -> String {
    let mut out = String::from("new HTMLRewriter()");
    for rule in &spec.rules {
        out.push_str(&format!(
            ".on({},{})",
            js_string_literal(&rule.selector),
            js_arg_expr(&rule.handler_js)
        ));
    }
    if let Some(doc_handler) = &spec.document_handler_js {
        out.push_str(&format!(".onDocument({})", js_arg_expr(doc_handler)));
    }
    out.push_str(&format!(".transform({})", js_arg_expr(&spec.response_js)));
    out
}

/// Emit an async read-through against `caches.default` that schedules cache fill with
/// `ctx.waitUntil(...)` so response TTFB never waits on cache persistence.
pub fn emit_edge_cache_read_through(spec: &EdgeCacheSpec) -> String {
    let key = js_arg_expr(&spec.cache_key_js);
    let ctx = &spec.ctx_js;
    let compute = js_arg_expr(&spec.compute_response_js);
    format!(
        "(async()=>{{const __ck={key},__c=caches.default,__hit=await __c.match(__ck);if(__hit)return __hit;const __res=await ({compute});if(__res.ok){ctx}.waitUntil(__c.put(__ck,__res.clone()));return __res}})()"
    )
}

/// Emit a `ctx.waitUntil(promise)` call.
pub fn emit_wait_until(spec: &WaitUntilSpec) -> String {
    format!("{}.waitUntil({})", spec.ctx_js, js_arg_expr(&spec.promise_js))
}

/// Emit a `ctx.passThroughOnException();` statement.
pub fn emit_pass_through_on_exception(ctx_js: &str) -> String {
    format!("{ctx_js}.passThroughOnException();")
}

/// Emit a typed Workers KV `get(...)` call avoiding redundant JS-side `JSON.parse` / decoding.
pub fn emit_kv_get(spec: &KvGetSpec) -> String {
    let key = js_arg_expr(&spec.key_js);
    let ty = js_string_literal(spec.read_type.as_js_type());
    match spec.cache_ttl_secs {
        Some(ttl) => format!("{}.get({key},{{type:{ty},cacheTtl:{ttl}}})", spec.binding_js),
        None => format!("{}.get({key},{ty})", spec.binding_js),
    }
}

/// Emit a batched D1 execution (`db.batch([...])`) collapsing N sequential RPCs into 1.
pub fn emit_d1_batch(spec: &D1BatchSpec) -> String {
    let items: Vec<String> = spec.statements_js.iter().map(|s| js_arg_expr(s)).collect();
    format!("{}.batch([{}])", spec.binding_js, items.join(","))
}

/// Emit a zero-copy R2 object streaming `Response` using `obj.writeHttpMetadata(headers)`.
pub fn emit_r2_stream_response(spec: &R2StreamResponseSpec) -> String {
    let obj = js_arg_expr(&spec.object_js);
    let not_found = js_arg_expr(&spec.not_found_js);
    format!(
        "((__o)=>{{if(__o===null)return {not_found};const __h=new Headers();__o.writeHttpMetadata(__h);if(__o.httpEtag)__h.set(\"etag\",__o.httpEtag);return new Response(__o.body,{{headers:__h}})}})({obj})"
    )
}

/// Emit a Durable Object stub resolution expression (`ns.get(ns.idFromName(...))`).
pub fn emit_durable_object_stub(spec: &DurableObjectStubSpec) -> String {
    let ns = &spec.namespace_js;
    match &spec.id_source {
        DurableObjectIdSource::Name(name_js) => {
            format!("{ns}.get({ns}.idFromName({}))", js_arg_expr(name_js))
        }
        DurableObjectIdSource::IdString(id_js) => {
            format!("{ns}.get({ns}.idFromString({}))", js_arg_expr(id_js))
        }
    }
}
