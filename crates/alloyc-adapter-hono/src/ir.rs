#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Options,
    Head,
    All,
}

impl HttpMethod {
    pub fn from_hono_method(m: &str) -> Option<Self> {
        match m {
            "get" | "GET" => Some(Self::Get),
            "post" | "POST" => Some(Self::Post),
            "put" | "PUT" => Some(Self::Put),
            "delete" | "DELETE" => Some(Self::Delete),
            "patch" | "PATCH" => Some(Self::Patch),
            "options" | "OPTIONS" => Some(Self::Options),
            "head" | "HEAD" => Some(Self::Head),
            "all" | "ALL" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Patch => "PATCH",
            Self::Options => "OPTIONS",
            Self::Head => "HEAD",
            Self::All => "ALL",
        }
    }
}

#[derive(Debug, Clone)]
pub enum PathSegment {
    Static(String),
    Param {
        name: String,
        regex: Option<String>,
        optional: bool,
    },
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct ParsedPath {
    pub raw: String,
    pub segments: Vec<PathSegment>,
    pub is_static: bool,
    pub has_wildcard: bool,
    pub has_embedded_wildcard: bool,
    pub has_optional: bool,
    pub param_names: Vec<String>,
}

/// Join a base/prefix path with a sub-path matching Hono v5's `mergePath`.
pub fn join_hono_paths(prefix: &str, sub: &str) -> String {
    let p = prefix.trim_end_matches('/');
    let s = if sub.is_empty() { "/" } else { sub };
    if p.is_empty() || p == "/" {
        if s.starts_with('/') {
            s.to_string()
        } else {
            format!("/{s}")
        }
    } else if s == "/" {
        p.to_string()
    } else if s.starts_with('/') {
        format!("{p}{s}")
    } else {
        format!("{p}/{s}")
    }
}

pub fn parse_hono_path(raw: &str) -> ParsedPath {
    let normalized = if raw.is_empty() {
        "/".to_string()
    } else if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("/{raw}")
    };

    if normalized == "/" {
        return ParsedPath {
            raw: normalized,
            segments: Vec::new(),
            is_static: true,
            has_wildcard: false,
            has_embedded_wildcard: false,
            has_optional: false,
            param_names: Vec::new(),
        };
    }

    let trimmed = normalized.strip_prefix('/').unwrap_or(&normalized);
    let mut segments = Vec::new();
    let mut param_names = Vec::new();
    let mut is_static = true;
    let mut has_wildcard = false;
    let mut has_embedded_wildcard = false;
    let mut has_optional = false;

    for part in trimmed.split('/') {
        if part == "*" {
            is_static = false;
            has_wildcard = true;
            segments.push(PathSegment::Wildcard);
        } else if let Some(rest) = part.strip_prefix(':') {
            is_static = false;
            let (base, optional) = if let Some(b) = rest.strip_suffix('?') {
                has_optional = true;
                (b, true)
            } else {
                (rest, false)
            };
            if let Some(brace_idx) = base.find('{')
                && base.ends_with('}') {
                    let name = base[..brace_idx].to_string();
                    if name.contains('*') {
                        has_embedded_wildcard = true;
                    }
                    let regex = base[brace_idx + 1..base.len() - 1].to_string();
                    param_names.push(name.clone());
                    segments.push(PathSegment::Param {
                        name,
                        regex: Some(regex),
                        optional,
                    });
                    continue;
                }
            if base.contains('*') {
                has_embedded_wildcard = true;
            }
            let name = base.to_string();
            param_names.push(name.clone());
            segments.push(PathSegment::Param {
                name,
                regex: None,
                optional,
            });
        } else {
            // Audit #17 P0.9: embedded wildcards inside a segment (e.g. `/changelog*`,
            // `/foo*bar`, `/api/*.json`) are NOT static literals in Hono's router!
            if part.contains('*') {
                is_static = false;
                has_wildcard = true;
                has_embedded_wildcard = true;
            }
            segments.push(PathSegment::Static(part.to_string()));
        }
    }

    ParsedPath {
        raw: normalized,
        segments,
        is_static,
        has_wildcard,
        has_embedded_wildcard,
        has_optional,
        param_names,
    }
}

/// Inlined Hono validator specification (`zValidator`/`sValidator`/`vValidator`).
#[derive(Debug, Clone)]
pub struct ValidatorSpecIr {
    pub target: String,
    pub schema_expr: String,
    pub hook_expr: Option<String>,
    /// True for `@hono/standard-validator` (`sValidator`), which always invokes
    /// `schema["~standard"].validate(val)` and returns `{ data, error: issues, success: false }`
    /// even when given a Zod v4 schema that also exposes `.safeParse`.
    pub is_standard: bool,
}

/// Lowered route or middleware handler.
#[derive(Debug, Clone)]
pub struct CompiledHandlerIr {
    pub raw_fn_source: String,
    /// When `Some`, handler was scalarized to direct `__ak_req` / `__ak_param_*` code (zero `_HonoCtx`).
    pub scalar_body_js: Option<String>,
    /// When `Some`, sync single-expression body (`(c) => expr`) that can be evaluated inline
    /// without allocating an IIFE closure.
    pub scalar_expr_js: Option<String>,
    pub scalar_is_async: bool,
    pub scalar_uses_query: bool,
    pub needs_full_ctx: bool,
    /// When `Some`, this handler is a compiled Hono validator (`zValidator`/`sValidator`/`vValidator`).
    pub validator: Option<ValidatorSpecIr>,
}

#[derive(Debug, Clone)]
pub struct RouteEntryIr {
    pub method: HttpMethod,
    pub path: ParsedPath,
    pub handlers: Vec<CompiledHandlerIr>,
    pub is_middleware: bool,
    /// Optional sub-app `.onError()` handler source wrapping this route's handlers.
    pub sub_on_error: Option<String>,
    /// Source span `(start, end)` of the registration statement/chain where this route's
    /// handler expressions must be evaluated once (never re-invoked per request).
    pub eval_span: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
pub struct HonoAppIr {
    pub var_name: String,
    pub routes: Vec<RouteEntryIr>,
    pub on_error_handler: Option<String>,
    pub on_error_span: Option<(usize, usize)>,
    pub not_found_handler: Option<String>,
    pub not_found_span: Option<(usize, usize)>,
    pub strict_trailing_slash: bool,
    pub track_route_meta: bool,
}

#[derive(Debug, Clone)]
pub struct HonoRuntimeRefs {
    pub path: String,
    pub dec: String,
    pub query: String,
    pub queries: String,
    pub json: String,
    pub text: String,
    pub html: String,
    pub html_esc: String,
    pub redirect: String,
    pub head: String,
    pub async_fin: String,
    pub not_found: String,
    pub on_error: String,
    pub make_app: String,
    pub make_app_h: String,
    pub ctx_class: String,
    pub run_chain: String,
    pub validate: String,
    pub wrap_sub_err: String,
}

impl HonoRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            path: format!("{prefix}_path"),
            dec: format!("{prefix}_dec"),
            query: format!("{prefix}_q"),
            queries: format!("{prefix}_qs"),
            json: format!("{prefix}_json"),
            text: format!("{prefix}_text"),
            html: format!("{prefix}_html"),
            html_esc: format!("{prefix}_esc"),
            redirect: format!("{prefix}_redir"),
            head: format!("{prefix}_head"),
            async_fin: format!("{prefix}_af"),
            not_found: format!("{prefix}_nf"),
            on_error: format!("{prefix}_err"),
            make_app: format!("{prefix}_app"),
            make_app_h: format!("{prefix}_apph"),
            ctx_class: format!("{prefix}_Ctx"),
            run_chain: format!("{prefix}_run"),
            validate: format!("{prefix}_val"),
            wrap_sub_err: format!("{prefix}_subErr"),
        }
    }
}
