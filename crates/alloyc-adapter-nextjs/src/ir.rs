//! Framework-specific Intermediate Representation (IR) for `alloyc-adapter-nextjs`.
//!
//! Pure data structures, typed errors, and matcher pattern parsing.

use rustc_hash::FxHashSet;
use serde::Serialize;
use thiserror::Error;

/// Typed errors produced by Next.js IR validation, matcher parsing, and lowering.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NextjsError {
    #[error("matcher pattern `{pattern}` must start with `/`")]
    MatcherMissingLeadingSlash { pattern: String },

    #[error("matcher pattern `{pattern}` uses complex regex syntax that requires runtime RegExp")]
    MatcherComplexRegex { pattern: String },

    #[error("matcher pattern `{pattern}` uses an unsupported modifier or empty segment")]
    MatcherUnsupportedSegment { pattern: String },

    #[error("unsupported redirect status code `{status}` (Next.js permits 301, 302, 303, 307, 308)")]
    UnsupportedRedirectStatus { status: u16 },
}

/// Half-open byte span `[start, end)` in the input bundle source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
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
    pub const fn contains(self, inner: Self) -> bool {
        inner.start >= self.start && inner.end <= self.end
    }
}

/// Collision-free runtime helper identifiers generated from `pick_safe_prefix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextjsRuntimeRefs {
    pub prefix: String,
    pub path_fn: String,
    pub query_fn: String,
    pub search_fn: String,
    pub json_hdrs_merge_fn: String,
    pub redirect_fn: String,
    pub middleware_hdrs_fn: String,
    pub matcher_fn: String,
}

impl NextjsRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            path_fn: format!("{prefix}_path"),
            query_fn: format!("{prefix}_q"),
            search_fn: format!("{prefix}_search"),
            json_hdrs_merge_fn: format!("{prefix}_jhm"),
            redirect_fn: format!("{prefix}_redir"),
            middleware_hdrs_fn: format!("{prefix}_mrh"),
            matcher_fn: format!("{prefix}_match"),
        }
    }
}

/// How a Next.js binding was discovered in the input bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum NextBindingOrigin {
    EsmImport,
    CjsRequire,
    SourceMapProvenance,
    AstFingerprint,
}

/// Metadata for an ESM `import ... from "next/server"` statement so we can cleanly
/// strip erased specifiers or delete the whole import when 100% of usages compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextServerImportStmt {
    pub span: ByteSpan,
    pub has_non_erasable_specifiers: bool,
    pub has_default_or_namespace: bool,
    pub kept_named_specifiers: Vec<String>,
    pub source_specifier: String,
}

/// All Next.js bindings detected across ESM imports, CJS requires, SourceMap V3 provenance,
/// and structural AST fingerprinting.
#[derive(Debug, Default, Clone)]
pub struct NextBindings {
    /// Local identifiers bound to `NextResponse` (e.g. `NextResponse`, `NR`, minified `t`).
    pub next_response_vars: FxHashSet<String>,
    /// Local identifiers bound to `NextRequest`.
    pub next_request_vars: FxHashSet<String>,
    /// Local namespace identifiers (`import * as ns from "next/server"` -> `ns.NextResponse`).
    pub next_server_namespaces: FxHashSet<String>,
    /// Local identifiers imported from `next/headers` (`headers`, `cookies`, `draftMode`).
    pub next_headers_vars: FxHashSet<String>,
    /// Local identifiers imported from `next/navigation` (`redirect`, `permanentRedirect`, `notFound`).
    pub next_navigation_vars: FxHashSet<String>,
    /// Local identifiers imported from `next/cache`.
    pub next_cache_vars: FxHashSet<String>,
    /// `next/server` ESM import statements for clean removal/rewriting when erased.
    pub next_server_imports: Vec<NextServerImportStmt>,
    /// Top-level declarations fingerprinted as bundled `next/server` classes/constructors.
    pub fingerprinted_decl_spans: Vec<ByteSpan>,
    /// Top-level alias declarations (`const NR = NextResponse;`) safe to drop when erased.
    pub alias_decl_spans: Vec<ByteSpan>,
    /// Bindings reassigned anywhere in the module (triggers soundness bailout).
    pub mutable_bindings: FxHashSet<String>,
    /// Origins observed during detection (useful for diagnostics and tests).
    pub origins: Vec<NextBindingOrigin>,
    /// True if any App Router / Edge Middleware export conventions exist in this module.
    pub has_route_or_middleware_exports: bool,
}

impl NextBindings {
    pub fn has_any_next_signal(&self) -> bool {
        !self.next_response_vars.is_empty()
            || !self.next_request_vars.is_empty()
            || !self.next_server_namespaces.is_empty()
            || !self.next_headers_vars.is_empty()
            || !self.next_navigation_vars.is_empty()
            || !self.next_cache_vars.is_empty()
            || self.has_route_or_middleware_exports
    }

    pub fn has_next_server(&self) -> bool {
        !self.next_response_vars.is_empty()
            || !self.next_request_vars.is_empty()
            || !self.next_server_namespaces.is_empty()
    }
}

/// A single static HTTP header `(lowercase_name, value)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct StaticHeaderEntry {
    pub name: String,
    pub value: String,
}

/// Static/semi-static `ResponseInit` extracted from the optional second argument to
/// `NextResponse.json` / `.redirect` / `.next` / `.rewrite`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseInitIr {
    pub static_status: Option<u16>,
    pub dynamic_status_js: Option<String>,
    pub dynamic_status_span: Option<ByteSpan>,
    pub status_text: Option<String>,
    pub static_headers: Vec<StaticHeaderEntry>,
    pub dynamic_headers_js: Option<String>,
    pub dynamic_headers_span: Option<ByteSpan>,
    pub request_headers_js: Option<String>,
    pub request_headers_span: Option<ByteSpan>,
}

impl ResponseInitIr {
    pub fn has_static_header(&self, name_lower: &str) -> bool {
        self.static_headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(name_lower))
    }

    pub fn upsert_static_header(&mut self, name: &str, value: String) {
        let lower = name.to_ascii_lowercase();
        if let Some(existing) = self.static_headers.iter_mut().find(|h| h.name == lower) {
            existing.value = value;
        } else {
            self.static_headers.push(StaticHeaderEntry { name: lower, value });
        }
    }

    pub fn is_fully_static(&self) -> bool {
        self.dynamic_status_js.is_none()
            && self.dynamic_headers_js.is_none()
            && self.request_headers_js.is_none()
    }
}

/// Lowerable `NextResponse.*(...)` call kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextResponseKind {
    Json {
        payload_js: String,
        static_json: Option<String>,
        init: Option<ResponseInitIr>,
    },
    Redirect {
        url_js: String,
        static_url: Option<String>,
        url_is_new_url_expr: bool,
        init: ResponseInitIr,
    },
    Next {
        init: Option<ResponseInitIr>,
    },
    Rewrite {
        dest_js: String,
        static_dest: Option<String>,
        dest_is_new_url_expr: bool,
        init: Option<ResponseInitIr>,
    },
}

/// One analyzed `NextResponse.*(...)` call site ready for lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextResponseSiteIr {
    pub span: ByteSpan,
    pub payload_span: Option<ByteSpan>,
    pub url_span: Option<ByteSpan>,
    pub kind: NextResponseKind,
    /// Consecutive static `res.headers.set("k", "v");` statements folded into `kind`'s headers.
    pub folded_header_stmt_spans: Vec<ByteSpan>,
}

/// A single segment in a static Next.js Edge Middleware `config.matcher` path pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum MatcherSegment {
    Literal(String),
    SingleParam,
    ZeroOrMore,
    OneOrMore,
}

/// Parsed static Next.js Edge Middleware matcher pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum MatcherPatternIr {
    /// Exact pathname match: `"/admin"`, `"/api/health"`.
    Exact(String),
    /// Prefix match with zero or more trailing segments: `"/api/:path*"` -> `"/api"` or `"/api/..."`.
    PrefixZeroOrMore(String),
    /// Prefix match with one or more trailing segments: `"/dashboard/:path+"` -> `"/dashboard/..."`.
    PrefixOneOrMore(String),
    /// General static segment match without RegExp: `"/users/:id/profile"`.
    Segments(Vec<MatcherSegment>),
}

/// Compiled middleware `config.matcher` IR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledMatcherIr {
    pub patterns: Vec<MatcherPatternIr>,
    pub config_span: ByteSpan,
}

/// Parse a static Next.js `config.matcher` path string into `MatcherPatternIr`.
///
/// Rejects complex regex syntax (`(`, `)`, `[`, `]`, `^`, `$`, `?`, `|`, `\`, `{`, `}`)
/// so negative lookaheads like `"/((?!api|_next/static).*)"` cleanly fall back to runtime RegExp.
pub fn parse_matcher_pattern(pattern: &str) -> Result<MatcherPatternIr, NextjsError> {
    if !pattern.starts_with('/') {
        return Err(NextjsError::MatcherMissingLeadingSlash {
            pattern: pattern.to_string(),
        });
    }
    if pattern
        .bytes()
        .any(|b| matches!(b, b'(' | b')' | b'[' | b']' | b'^' | b'$' | b'?' | b'|' | b'\\' | b'{' | b'}'))
    {
        return Err(NextjsError::MatcherComplexRegex {
            pattern: pattern.to_string(),
        });
    }

    if !pattern.contains(':') && !pattern.contains('*') && !pattern.contains('+') {
        return Ok(MatcherPatternIr::Exact(pattern.to_string()));
    }

    let trimmed = pattern.trim_start_matches('/');
    let raw_segs: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    };

    let mut segments: Vec<MatcherSegment> = Vec::with_capacity(raw_segs.len());
    for (idx, seg) in raw_segs.iter().enumerate() {
        if seg.is_empty() {
            return Err(NextjsError::MatcherUnsupportedSegment {
                pattern: pattern.to_string(),
            });
        }
        let is_last = idx + 1 == raw_segs.len();
        if let Some(param_body) = seg.strip_prefix(':') {
            if param_body.is_empty() {
                return Err(NextjsError::MatcherUnsupportedSegment {
                    pattern: pattern.to_string(),
                });
            }
            if let Some(name) = param_body.strip_suffix('*') {
                if !is_last || name.is_empty() || !is_ident_ascii(name) {
                    return Err(NextjsError::MatcherUnsupportedSegment {
                        pattern: pattern.to_string(),
                    });
                }
                segments.push(MatcherSegment::ZeroOrMore);
            } else if let Some(name) = param_body.strip_suffix('+') {
                if !is_last || name.is_empty() || !is_ident_ascii(name) {
                    return Err(NextjsError::MatcherUnsupportedSegment {
                        pattern: pattern.to_string(),
                    });
                }
                segments.push(MatcherSegment::OneOrMore);
            } else if is_ident_ascii(param_body) {
                segments.push(MatcherSegment::SingleParam);
            } else {
                return Err(NextjsError::MatcherUnsupportedSegment {
                    pattern: pattern.to_string(),
                });
            }
        } else if seg.contains(':') || seg.contains('*') || seg.contains('+') {
            return Err(NextjsError::MatcherUnsupportedSegment {
                pattern: pattern.to_string(),
            });
        } else {
            segments.push(MatcherSegment::Literal((*seg).to_string()));
        }
    }

    // Simplify prefix wildcard patterns: `/a/b/:path*` and `/a/b/:path+`
    if let Some(last) = segments.last() {
        let all_prefix_literal = segments[..segments.len() - 1]
            .iter()
            .all(|s| matches!(s, MatcherSegment::Literal(_)));
        if all_prefix_literal {
            let prefix = build_literal_prefix(&segments[..segments.len() - 1]);
            match last {
                MatcherSegment::ZeroOrMore => {
                    return Ok(MatcherPatternIr::PrefixZeroOrMore(prefix));
                }
                MatcherSegment::OneOrMore => {
                    return Ok(MatcherPatternIr::PrefixOneOrMore(prefix));
                }
                MatcherSegment::Literal(_) | MatcherSegment::SingleParam => {}
            }
        }
    }

    Ok(MatcherPatternIr::Segments(segments))
}

fn is_ident_ascii(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn build_literal_prefix(segments: &[MatcherSegment]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for seg in segments {
        if let MatcherSegment::Literal(lit) = seg {
            out.push('/');
            out.push_str(lit);
        }
    }
    out
}

/// Validate Next.js redirect status codes (`301 | 302 | 303 | 307 | 308`).
pub fn validate_redirect_status(status: u16) -> Result<u16, NextjsError> {
    match status {
        301 | 302 | 303 | 307 | 308 => Ok(status),
        _ => Err(NextjsError::UnsupportedRedirectStatus { status }),
    }
}

/// Scalarized `req.nextUrl.*` access edit inside a Next.js handler or middleware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestScalarKind {
    Pathname { req_var: String },
    PathnameLocal { local_var: String },
    SearchParamGet { req_var: String, key_js: String },
    SearchParamHas { req_var: String, key_js: String },
    Search { req_var: String },
    Href { req_var: String },
    /// Rewrites `const { pathname, search } = req.nextUrl` declarator into direct local bindings.
    Destructure {
        req_var: String,
        bindings: Vec<DestructuredNextUrlProp>,
    },
}

/// One destructured property from `const { pathname: p, search } = req.nextUrl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestructuredNextUrlProp {
    pub prop: NextUrlScalarProp,
    pub local_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextUrlScalarProp {
    Pathname,
    Search,
    Href,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestScalarSiteIr {
    pub span: ByteSpan,
    pub kind: RequestScalarKind,
}

/// Hoisted `const __ak_next_pN = __ak_next_path(req.url);` injection at the start of a handler body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathnameHoistIr {
    pub insert_offset: usize,
    pub local_var: String,
    pub req_var: String,
}

/// One exact-match arm in a compiled static `pathname` dispatch chain (`if`/`else if` or `switch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathnameArmIr {
    pub path: String,
    pub body_span: ByteSpan,
    pub is_block: bool,
}

/// Compiled static `pathname` equality chain lowered via `alloyc-codegen-js` string dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathnameDispatchIr {
    pub stmt_span: ByteSpan,
    pub scrutinee_span: ByteSpan,
    pub scrutinee_js: String,
    pub arms: Vec<PathnameArmIr>,
    pub default_span: Option<ByteSpan>,
    pub default_is_block: bool,
}

/// A compiled runtime matcher-runner call site (e.g. `getMiddlewareRouteMatcher(config.matcher)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherRunnerSiteIr {
    pub span: ByteSpan,
}

/// Pure static `export const metadata = ...` / `viewport` / `generateMetadata()` folding site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMetadataFoldIr {
    pub span: ByteSpan,
    pub folded_js: String,
    pub export_name: String,
}
