//! Bun native `Bun.serve({ routes, fetch })` HTTP server lowering.
//!
//! Bun's native Zig router (`routes` option on `Bun.serve`) dispatches static literal paths,
//! parameterized segments (`/users/:id`), and per-method route maps directly in native code
//! before entering JavaScript, avoiding JS URL parsing and unnecessary `Request` allocations
//! for constant static `Response` entries.

use crate::expr::wrap_arg;
use crate::BunTarget;
use alloyc_codegen_js::js_string_literal;
use std::collections::HashSet;

/// A single HTTP method binding inside a `Bun.serve` route method map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BunMethodRoute {
    pub method: String,
    pub fn_js: String,
}

/// Target response or callback bound to a single `Bun.serve` route path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BunRouteTarget {
    /// Constant immutable `Response` expression (e.g. `new Response("ok")`).
    /// Only sound for side-effect-free GET/HEAD responses with static body and headers.
    StaticResponse { expr_js: String },
    /// Function expression `(req) => Response | Promise<Response>` for all methods.
    Callback { fn_js: String },
    /// Per-HTTP-method callback map `{ GET: fn, POST: fn, ... }`.
    MethodMap(Vec<BunMethodRoute>),
}

/// A single entry in `Bun.serve({ routes: { ... } })`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BunRouteEntry {
    pub path: String,
    pub target: BunRouteTarget,
}

/// Framework-agnostic specification for lowering an HTTP server to `Bun.serve(...)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BunServeSpec {
    pub port_js: Option<String>,
    pub hostname_js: Option<String>,
    pub routes: Vec<BunRouteEntry>,
    pub fetch_js: Option<String>,
    pub error_js: Option<String>,
}

fn is_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn emit_method_map(methods: &[BunMethodRoute]) -> String {
    let mut seen_methods: HashSet<String> = HashSet::with_capacity(methods.len());
    let mut method_fields: Vec<String> = Vec::with_capacity(methods.len());
    for entry in methods {
        let upper = entry.method.trim().to_ascii_uppercase();
        if upper.is_empty() || !seen_methods.insert(upper.clone()) {
            continue;
        }
        let m_key = if is_js_ident(&upper) {
            upper
        } else {
            js_string_literal(&upper)
        };
        method_fields.push(format!("{m_key}:{}", wrap_arg(&entry.fn_js)));
    }
    format!("{{{}}}", method_fields.join(","))
}

fn emit_route_target(target: &BunRouteTarget) -> String {
    match target {
        BunRouteTarget::StaticResponse { expr_js } => wrap_arg(expr_js),
        BunRouteTarget::Callback { fn_js } => wrap_arg(fn_js),
        BunRouteTarget::MethodMap(methods) => emit_method_map(methods),
    }
}

fn emit_routes_object(routes: &[BunRouteEntry]) -> Option<String> {
    if routes.is_empty() {
        return None;
    }
    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(routes.len());
    let mut route_entries: Vec<String> = Vec::with_capacity(routes.len());
    for entry in routes {
        if !seen_paths.insert(entry.path.as_str()) {
            continue;
        }
        let key = js_string_literal(&entry.path);
        let value = emit_route_target(&entry.target);
        route_entries.push(format!("{key}:{value}"));
    }
    if route_entries.is_empty() {
        None
    } else {
        Some(format!("routes:{{{}}}", route_entries.join(",")))
    }
}

impl BunTarget {
    /// Lower an HTTP server specification to Bun's native `Bun.serve({ routes, fetch })`.
    pub fn emit_serve(&self, spec: &BunServeSpec) -> String {
        let mut fields: Vec<String> = Vec::new();

        if let Some(port) = spec.port_js.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            fields.push(format!("port:{}", wrap_arg(port)));
        }
        if let Some(host) = spec
            .hostname_js
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fields.push(format!("hostname:{}", wrap_arg(host)));
        }
        if let Some(routes_field) = emit_routes_object(&spec.routes) {
            fields.push(routes_field);
        }
        if let Some(fetch) = spec
            .fetch_js
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fields.push(format!("fetch:{}", wrap_arg(fetch)));
        }
        if let Some(error) = spec
            .error_js
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            fields.push(format!("error:{}", wrap_arg(error)));
        }

        format!("Bun.serve({{{}}})", fields.join(","))
    }
}
