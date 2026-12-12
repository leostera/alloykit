//! Post-bundle **Next.js App Router / Edge Middleware / Server** AOT compiler adapter
//! (`NextjsAdapter`) for `alloyc`.
//!
//! All Next.js IR (`ir`), Oxc AST analysis (`analyze`), and JS lowering + inline runtime
//! (`codegen`) live strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_nextjs_module, detect_nextjs_bindings, pre_normalize_nextjs};
use crate::codegen::{
    emit_matcher_predicate, emit_next_response_expr, emit_nextjs_runtime, emit_pathname_dispatch,
    HoistedInitTable, NextjsRuntimeFeature,
};
use crate::ir::{
    ByteSpan, NextResponseKind, NextUrlScalarProp, NextjsRuntimeRefs, RequestScalarKind,
};
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_ast::ast::Statement;
use rustc_hash::FxHashSet;
use std::collections::BTreeSet;

/// Post-bundle Next.js App Router / Edge / Server AOT adapter implementing `BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NextjsAdapter;

/// Top-level init markers safe to drop when `next/server` is 100% erased.
/// Never include strings that appear in emitted `__ak_next_*` runtime code.
const NEXTJS_ERASURE_INIT_MARKERS: &[&str] = &[
    "Symbol.for(\"next.response\")",
    "Symbol.for(\"next.request\")",
    "Symbol(\"internal response\")",
    "Symbol(\"internal request\")",
    "__nextDefaultLocale",
];

/// Declaration markers identifying bundled `next/server` runtime classes when SourceMap V3
/// provenance is unavailable. Carefully excludes strings emitted by `alloyc-adapter-nextjs`.
const NEXTJS_ERASURE_DECL_MARKERS: &[&str] = &[
    "ResponseCookies",
    "RequestCookies",
    "NextResponse",
    "NextRequest",
    "NextURL",
    "next/dist/server/web",
    "internal response",
    "internal request",
    "x-middleware-set-cookie",
    "x-middleware-skip",
];

struct RenderedEdit {
    span: ByteSpan,
    replacement: String,
}

impl BundleAdapter for NextjsAdapter {
    fn name(&self) -> &'static str {
        "nextjs"
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        pre_normalize_nextjs(ctx)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bindings = detect_nextjs_bindings(ctx);
        if !bindings.has_any_next_signal() {
            return AdapterResult::default();
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_next");
        let rt = NextjsRuntimeRefs::with_prefix(&prefix);
        let analysis = analyze_nextjs_module(ctx, &bindings, &prefix);

        let total_candidates = analysis.response_sites.len()
            + analysis.request_scalars.len()
            + analysis.pathname_dispatches.len()
            + analysis.matcher_runner_sites.len()
            + analysis.metadata_folds.len();

        if total_candidates == 0 {
            return AdapterResult {
                diagnostics: analysis.diagnostics,
                ..AdapterResult::default()
            };
        }

        let mut used_runtime: BTreeSet<NextjsRuntimeFeature> = BTreeSet::new();
        let mut hoisted_inits = HoistedInitTable::new(&prefix);
        let mut extra_hoisted_decls: Vec<String> = Vec::new();

        // 1. Render scalarized `req.nextUrl.*` edits
        let mut scalar_edits: Vec<RenderedEdit> = Vec::with_capacity(analysis.request_scalars.len());
        for site in &analysis.request_scalars {
            let replacement = render_request_scalar(&site.kind, &rt, &mut used_runtime);
            scalar_edits.push(RenderedEdit {
                span: site.span,
                replacement,
            });
        }
        let mut scalar_consumed = vec![false; scalar_edits.len()];

        // 2. Render `NextResponse.*` edits (composing any nested `req.nextUrl.*` scalar edits inside args)
        let mut response_edits: Vec<RenderedEdit> = Vec::with_capacity(analysis.response_sites.len());
        let mut folded_deletions: Vec<ByteSpan> = Vec::new();

        for site in &analysis.response_sites {
            let mut kind = site.kind.clone();
            compose_scalars_into_response_kind(
                ctx.source,
                site.payload_span,
                site.url_span,
                &mut kind,
                &scalar_edits,
                &mut scalar_consumed,
            );
            // Also mark any remaining scalar edit inside the full call span as consumed
            for (i, se) in scalar_edits.iter().enumerate() {
                if site.span.contains(se.span) {
                    scalar_consumed[i] = true;
                }
            }
            let replacement = emit_next_response_expr(
                &kind,
                &rt,
                &mut hoisted_inits,
                &mut used_runtime,
                ctx.target,
            );
            response_edits.push(RenderedEdit {
                span: site.span,
                replacement,
            });
            folded_deletions.extend(site.folded_header_stmt_spans.iter().copied());
        }

        let mut response_consumed = vec![false; response_edits.len()];
        let mut folded_del_consumed = vec![false; folded_deletions.len()];

        // 3. Render compiled `pathname` dispatch tables (composing inner response + scalar edits)
        let mut final_edits: Vec<TextEdit> = Vec::new();
        for (idx, disp) in analysis.pathname_dispatches.iter().enumerate() {
            let mut dispatch = disp.clone();
            if let Some(se) = scalar_edits
                .iter()
                .find(|e| e.span == dispatch.scrutinee_span)
            {
                dispatch.scrutinee_js = se.replacement.clone();
            }

            let mut arm_bodies: Vec<(String, String)> = Vec::with_capacity(dispatch.arms.len());
            for arm in &dispatch.arms {
                let body = apply_inner_edits_to_span(
                    ctx.source,
                    arm.body_span,
                    &response_edits,
                    &mut response_consumed,
                    &scalar_edits,
                    &mut scalar_consumed,
                    &folded_deletions,
                    &mut folded_del_consumed,
                );
                arm_bodies.push((arm.path.clone(), body));
            }
            let default_body = dispatch.default_span.map(|def_sp| {
                apply_inner_edits_to_span(
                    ctx.source,
                    def_sp,
                    &response_edits,
                    &mut response_consumed,
                    &scalar_edits,
                    &mut scalar_consumed,
                    &folded_deletions,
                    &mut folded_del_consumed,
                )
            });

            // Consume any scalar edits inside the dispatch's `if`/`else if` test expressions
            for (i, se) in scalar_edits.iter().enumerate() {
                if dispatch.stmt_span.contains(se.span) {
                    scalar_consumed[i] = true;
                }
            }

            let tbl_var = format!("{prefix}_dt{idx}");
            let emitted =
                emit_pathname_dispatch(&dispatch, arm_bodies, default_body, &tbl_var, ctx.target);
            if let Some(decl) = emitted.hoisted_decl {
                extra_hoisted_decls.push(decl);
            }
            final_edits.push(TextEdit::new(
                dispatch.stmt_span.start,
                dispatch.stmt_span.end,
                emitted.dispatch_stmt,
            ));
        }

        // 4. Add remaining non-consumed edits
        for (i, re) in response_edits.into_iter().enumerate() {
            if !response_consumed[i] {
                final_edits.push(TextEdit::new(re.span.start, re.span.end, re.replacement));
            }
        }
        for (i, sp) in folded_deletions.into_iter().enumerate() {
            if !folded_del_consumed[i] {
                final_edits.push(TextEdit::delete(sp.start, sp.end));
            }
        }
        for (i, se) in scalar_edits.into_iter().enumerate() {
            if !scalar_consumed[i] {
                final_edits.push(TextEdit::new(se.span.start, se.span.end, se.replacement));
            }
        }

        // 5. Hoisted per-handler pathname locals (`const __ak_next_p0 = __ak_next_path(req.url);`)
        for hoist in &analysis.pathname_hoists {
            used_runtime.insert(NextjsRuntimeFeature::PathFn);
            final_edits.push(TextEdit::insert(
                hoist.insert_offset,
                format!(
                    "const {}={}({}.url);",
                    hoist.local_var, rt.path_fn, hoist.req_var
                ),
            ));
        }

        // 6. Compiled matcher runner replacements (`getMiddlewareRouteMatcher(config.matcher)`)
        if let Some(matcher) = &analysis.compiled_matcher
            && !analysis.matcher_runner_sites.is_empty()
        {
            let pred_decl = emit_matcher_predicate(matcher, &rt.matcher_fn, &prefix, ctx.target);
            extra_hoisted_decls.push(pred_decl);
            for site in &analysis.matcher_runner_sites {
                final_edits.push(TextEdit::new(
                    site.span.start,
                    site.span.end,
                    rt.matcher_fn.clone(),
                ));
            }
        }

        // 7. Static metadata / viewport / generateMetadata folds
        for fold in &analysis.metadata_folds {
            final_edits.push(TextEdit::new(
                fold.span.start,
                fold.span.end,
                fold.folded_js.clone(),
            ));
        }

        // 8. Strip erased `next/server` imports & aliases when 100% compiled
        let mut erased_packages = FxHashSet::default();
        let mut erasure_init_markers = Vec::new();
        let mut erasure_decl_markers = Vec::new();
        if analysis.can_erase_next_server {
            for imp in &bindings.next_server_imports {
                if !imp.has_non_erasable_specifiers {
                    final_edits.push(TextEdit::delete(imp.span.start, imp.span.end));
                }
            }
            for sp in &bindings.alias_decl_spans {
                final_edits.push(TextEdit::delete(sp.start, sp.end));
            }
            erased_packages.insert("next".to_string());
            erased_packages.insert("next/server".to_string());
            erasure_init_markers.extend_from_slice(NEXTJS_ERASURE_INIT_MARKERS);
            erasure_decl_markers.extend_from_slice(NEXTJS_ERASURE_DECL_MARKERS);
        }

        // 9. Insert runtime helpers + hoisted ResponseInits right after surviving `import` statements
        let runtime_code = emit_nextjs_runtime(
            &rt,
            &used_runtime,
            &hoisted_inits,
            &extra_hoisted_decls,
            ctx.target,
        );
        if !runtime_code.is_empty() {
            let insert_at = find_prelude_insert_offset(ctx, &bindings, analysis.can_erase_next_server);
            let prefix_nl = if insert_at > 0 { "\n" } else { "" };
            final_edits.push(TextEdit::insert(
                insert_at,
                format!("{prefix_nl}{runtime_code}\n"),
            ));
        }

        let compiled_sites = analysis.response_sites.len()
            + analysis.request_scalars.len()
            + analysis.pathname_dispatches.len()
            + analysis.matcher_runner_sites.len()
            + analysis.metadata_folds.len();

        AdapterResult {
            edits: deduplicate_non_overlapping_edits(final_edits),
            compiled_sites,
            erased_packages,
            erasure_init_markers,
            erasure_decl_markers,
            diagnostics: analysis.diagnostics,
        }
    }
}

fn render_request_scalar(
    kind: &RequestScalarKind,
    rt: &NextjsRuntimeRefs,
    used_runtime: &mut BTreeSet<NextjsRuntimeFeature>,
) -> String {
    match kind {
        RequestScalarKind::Pathname { req_var } => {
            used_runtime.insert(NextjsRuntimeFeature::PathFn);
            format!("{}({req_var}.url)", rt.path_fn)
        }
        RequestScalarKind::PathnameLocal { local_var } => local_var.clone(),
        RequestScalarKind::SearchParamGet { req_var, key_js } => {
            used_runtime.insert(NextjsRuntimeFeature::QueryFn);
            format!("({}({req_var}.url,{key_js})??null)", rt.query_fn)
        }
        RequestScalarKind::SearchParamHas { req_var, key_js } => {
            used_runtime.insert(NextjsRuntimeFeature::QueryFn);
            format!("({}({req_var}.url,{key_js})!==undefined)", rt.query_fn)
        }
        RequestScalarKind::Search { req_var } => {
            used_runtime.insert(NextjsRuntimeFeature::SearchFn);
            format!("{}({req_var}.url)", rt.search_fn)
        }
        RequestScalarKind::Href { req_var } => format!("{req_var}.url"),
        RequestScalarKind::Destructure { req_var, bindings } => {
            let parts: Vec<String> = bindings
                .iter()
                .map(|b| {
                    let rhs = match b.prop {
                        NextUrlScalarProp::Pathname => {
                            used_runtime.insert(NextjsRuntimeFeature::PathFn);
                            format!("{}({req_var}.url)", rt.path_fn)
                        }
                        NextUrlScalarProp::Search => {
                            used_runtime.insert(NextjsRuntimeFeature::SearchFn);
                            format!("{}({req_var}.url)", rt.search_fn)
                        }
                        NextUrlScalarProp::Href => format!("{req_var}.url"),
                    };
                    format!("{}={rhs}", b.local_name)
                })
                .collect();
            parts.join(",")
        }
    }
}

fn compose_scalars_into_init(
    source: &str,
    init: &mut crate::ir::ResponseInitIr,
    scalar_edits: &[RenderedEdit],
    scalar_consumed: &mut [bool],
) {
    if let Some(sp) = init.dynamic_status_span
        && let Some(rewritten) =
            apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
    {
        init.dynamic_status_js = Some(rewritten);
    }
    if let Some(sp) = init.dynamic_headers_span
        && let Some(rewritten) =
            apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
    {
        init.dynamic_headers_js = Some(rewritten);
    }
    if let Some(sp) = init.request_headers_span
        && let Some(rewritten) =
            apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
    {
        init.request_headers_js = Some(rewritten);
    }
}

fn compose_scalars_into_response_kind(
    source: &str,
    payload_span: Option<ByteSpan>,
    url_span: Option<ByteSpan>,
    kind: &mut NextResponseKind,
    scalar_edits: &[RenderedEdit],
    scalar_consumed: &mut [bool],
) {
    match kind {
        NextResponseKind::Json {
            payload_js,
            static_json,
            init,
        } => {
            if static_json.is_none()
                && let Some(sp) = payload_span
                && let Some(rewritten) =
                    apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
            {
                *payload_js = rewritten;
            }
            if let Some(i) = init {
                compose_scalars_into_init(source, i, scalar_edits, scalar_consumed);
            }
        }
        NextResponseKind::Redirect {
            url_js,
            static_url,
            init,
            ..
        } => {
            if static_url.is_none()
                && let Some(sp) = url_span
                && let Some(rewritten) =
                    apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
            {
                *url_js = rewritten;
            }
            compose_scalars_into_init(source, init, scalar_edits, scalar_consumed);
        }
        NextResponseKind::Rewrite {
            dest_js,
            static_dest,
            init,
            ..
        } => {
            if static_dest.is_none()
                && let Some(sp) = url_span
                && let Some(rewritten) =
                    apply_scalar_edits_in_span(source, sp, scalar_edits, scalar_consumed)
            {
                *dest_js = rewritten;
            }
            if let Some(i) = init {
                compose_scalars_into_init(source, i, scalar_edits, scalar_consumed);
            }
        }
        NextResponseKind::Next { init } => {
            if let Some(i) = init {
                compose_scalars_into_init(source, i, scalar_edits, scalar_consumed);
            }
        }
    }
}

fn apply_scalar_edits_in_span(
    source: &str,
    outer: ByteSpan,
    scalar_edits: &[RenderedEdit],
    scalar_consumed: &mut [bool],
) -> Option<String> {
    let mut rel_edits = Vec::new();
    for (i, se) in scalar_edits.iter().enumerate() {
        if !scalar_consumed[i] && outer.contains(se.span) {
            scalar_consumed[i] = true;
            rel_edits.push(TextEdit::new(
                se.span.start - outer.start,
                se.span.end - outer.start,
                se.replacement.clone(),
            ));
        }
    }
    if rel_edits.is_empty() {
        None
    } else {
        Some(apply_text_edits(&source[outer.start..outer.end], &rel_edits))
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_inner_edits_to_span(
    source: &str,
    outer: ByteSpan,
    response_edits: &[RenderedEdit],
    response_consumed: &mut [bool],
    scalar_edits: &[RenderedEdit],
    scalar_consumed: &mut [bool],
    folded_deletions: &[ByteSpan],
    folded_del_consumed: &mut [bool],
) -> String {
    let mut rel_edits: Vec<TextEdit> = Vec::new();
    for (i, re) in response_edits.iter().enumerate() {
        if !response_consumed[i] && outer.contains(re.span) {
            response_consumed[i] = true;
            rel_edits.push(TextEdit::new(
                re.span.start - outer.start,
                re.span.end - outer.start,
                re.replacement.clone(),
            ));
        }
    }
    for (i, sp) in folded_deletions.iter().enumerate() {
        if !folded_del_consumed[i] && outer.contains(*sp) {
            folded_del_consumed[i] = true;
            rel_edits.push(TextEdit::delete(sp.start - outer.start, sp.end - outer.start));
        }
    }
    for (i, se) in scalar_edits.iter().enumerate() {
        if !scalar_consumed[i] && outer.contains(se.span) {
            scalar_consumed[i] = true;
            rel_edits.push(TextEdit::new(
                se.span.start - outer.start,
                se.span.end - outer.start,
                se.replacement.clone(),
            ));
        }
    }
    if rel_edits.is_empty() {
        source[outer.start..outer.end].to_string()
    } else {
        apply_text_edits(&source[outer.start..outer.end], &rel_edits)
    }
}

fn find_prelude_insert_offset(
    ctx: &AdapterContext<'_>,
    bindings: &crate::ir::NextBindings,
    erasing_next_server: bool,
) -> usize {
    let mut offset = 0usize;
    for stmt in &ctx.program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let sp = ByteSpan::new(imp.span.start as usize, imp.span.end as usize);
        let being_deleted = erasing_next_server
            && bindings
                .next_server_imports
                .iter()
                .any(|i| i.span == sp && !i.has_non_erasable_specifiers);
        if !being_deleted {
            offset = sp.end;
        }
    }
    offset
}

fn deduplicate_non_overlapping_edits(mut edits: Vec<TextEdit>) -> Vec<TextEdit> {
    edits.sort_by_key(|e| (e.start, e.end));
    let mut out: Vec<TextEdit> = Vec::with_capacity(edits.len());
    let mut last_end = 0usize;
    for edit in edits {
        if edit.start >= last_end {
            last_end = edit.end;
            out.push(edit);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{parse_matcher_pattern, MatcherPatternIr, MatcherSegment, NextjsError};
    use alloyc_adapter::DiagnosticKind;
    use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_adapter(source: &str, target: &alloyc_air::TargetProfile) -> (String, AdapterResult) {
        let adapter = NextjsAdapter;
        let alloc0 = Allocator::default();
        let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
        let ctx0 = AdapterContext {
            source,
            program: &parsed0.program,
            provenance: None,
            target,
        };
        let norm = adapter.pre_normalize(&ctx0);
        let normalized = if norm.is_empty() {
            source.to_string()
        } else {
            apply_text_edits(source, &norm)
        };
        let alloc1 = Allocator::default();
        let parsed1 = Parser::new(&alloc1, &normalized, SourceType::mjs()).parse();
        let ctx1 = AdapterContext {
            source: &normalized,
            program: &parsed1.program,
            provenance: None,
            target,
        };
        let res = adapter.transform(&ctx1);
        let out = apply_text_edits(&normalized, &res.edits);
        (out, res)
    }

    #[test]
    fn parses_static_matcher_patterns_and_rejects_complex_regex() {
        assert_eq!(
            parse_matcher_pattern("/admin").expect("exact"),
            MatcherPatternIr::Exact("/admin".into())
        );
        assert_eq!(
            parse_matcher_pattern("/api/:path*").expect("prefix*"),
            MatcherPatternIr::PrefixZeroOrMore("/api".into())
        );
        assert_eq!(
            parse_matcher_pattern("/dashboard/:path+").expect("prefix+"),
            MatcherPatternIr::PrefixOneOrMore("/dashboard".into())
        );
        assert_eq!(
            parse_matcher_pattern("/users/:id/settings").expect("segments"),
            MatcherPatternIr::Segments(vec![
                MatcherSegment::Literal("users".into()),
                MatcherSegment::SingleParam,
                MatcherSegment::Literal("settings".into()),
            ])
        );
        assert!(matches!(
            parse_matcher_pattern("/((?!api|_next/static).*)"),
            Err(NextjsError::MatcherComplexRegex { .. })
        ));
        assert!(matches!(
            parse_matcher_pattern("api/foo"),
            Err(NextjsError::MatcherMissingLeadingSlash { .. })
        ));
    }

    #[test]
    fn pre_serializes_static_json_and_hoists_headers_by_target() {
        let src = r#"
import { NextResponse } from "next/server";
const VERSION = "2.1.0";
export function GET() {
  return NextResponse.json({ ok: true, version: VERSION });
}
"#;
        let (wd_out, wd_res) = run_adapter(src, &CLOUDFLARE_WORKERD_V8);
        assert_eq!(wd_res.compiled_sites, 1);
        assert!(wd_res.erased_packages.contains("next/server"));
        assert!(!wd_out.contains("next/server"));
        assert!(!wd_out.contains("JSON.stringify"));
        assert!(wd_out.contains("new Headers("));
        assert!(wd_out.contains("\\\"ok\\\":true"));
        assert!(wd_out.contains("\\\"version\\\":\\\"2.1.0\\\""));

        let (gen_out, _) = run_adapter(src, &GENERIC_ES_ANY);
        assert!(!gen_out.contains("new Headers("));
        assert!(gen_out.contains("{\"content-type\":\"application/json\"}"));

        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &wd_out, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty(), "{:?}\n{wd_out}", parsed.diagnostics);
    }

    #[test]
    fn dynamic_json_adapts_between_workerd_and_bun() {
        let src = r#"
import { NextResponse } from "next/server";
export function POST(data) {
  return NextResponse.json(data);
}
"#;
        let (bun_out, bun_res) = run_adapter(src, &OVEN_BUN_JSC);
        assert_eq!(bun_res.compiled_sites, 1);
        assert!(bun_out.contains("Response.json(data,"));

        let (wd_out, wd_res) = run_adapter(src, &CLOUDFLARE_WORKERD_V8);
        assert_eq!(wd_res.compiled_sites, 1);
        assert!(wd_out.contains("new Response(JSON.stringify(data),"));
    }

    #[test]
    fn folds_middleware_header_chain_and_scalarizes_next_url() {
        let src = r#"
import { NextResponse } from "next/server";
export function middleware(req) {
  const { pathname } = req.nextUrl;
  if (pathname === "/old") {
    return NextResponse.redirect("https://example.com/new", 301);
  }
  const res = NextResponse.next();
  res.headers.set("x-frame-options", "DENY");
  res.headers.set("x-powered-by", "alloykit");
  return res;
}
"#;
        let (out, res) = run_adapter(src, &CLOUDFLARE_WORKERD_V8);
        assert!(res.compiled_sites >= 3);
        assert!(res.erased_packages.contains("next/server"));
        assert!(!out.contains("req.nextUrl"));
        assert!(!out.contains("NextResponse"));
        assert!(out.contains("\"x-middleware-next\":\"1\""));
        assert!(out.contains("\"x-frame-options\":\"DENY\""));
        assert!(out.contains("\"x-powered-by\":\"alloykit\""));
        assert!(out.contains("\"location\":\"https://example.com/new\""));
        assert!(out.contains("status:301"));

        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, &out, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty(), "{:?}\n{out}", parsed.diagnostics);
    }

    #[test]
    fn bails_out_soundly_on_cookies_geo_ip_i18n_waituntil_and_shadowing() {
        let cases = [
            (
                "response cookies",
                "nextjs.cookies.fallback",
                r#"
import { NextResponse } from "next/server";
export function GET() {
  const res = NextResponse.json({ ok: true });
  res.cookies.set("sid", "123");
  return res;
}
"#,
            ),
            (
                "request geo",
                "nextjs.request_geo.fallback",
                r#"
import { NextResponse } from "next/server";
export function middleware(req) {
  const country = req.geo?.country;
  if (req.nextUrl.pathname === "/a") return NextResponse.json({ country });
  return NextResponse.next();
}
"#,
            ),
            (
                "request ip",
                "nextjs.request_ip.fallback",
                r#"
import { NextResponse } from "next/server";
export function middleware(req) {
  const ip = req.ip;
  return NextResponse.json({ ip, path: req.nextUrl.pathname });
}
"#,
            ),
            (
                "basePath / i18n",
                "nextjs.i18n_basepath.fallback",
                r#"
import { NextResponse } from "next/server";
export function middleware(req) {
  if (req.nextUrl.locale === "fr") return NextResponse.next();
  return NextResponse.next();
}
"#,
            ),
            (
                "waitUntil",
                "nextjs.wait_until.fallback",
                r#"
import { NextResponse } from "next/server";
export function middleware(req, event) {
  event.waitUntil(fetch("https://logs.example.com"));
  if (req.nextUrl.pathname === "/x") return NextResponse.next();
  return NextResponse.next();
}
"#,
            ),
            (
                "shadowed NextResponse",
                "nextjs.shadowed_binding.fallback",
                r#"
import { NextResponse } from "next/server";
export function GET(NextResponse) {
  return NextResponse.json({ shadowed: true });
}
"#,
            ),
        ];

        for (label, expected_code, src) in cases {
            let (_out, res) = run_adapter(src, &CLOUDFLARE_WORKERD_V8);
            assert!(
                res.diagnostics
                    .iter()
                    .any(|d| d.kind == DiagnosticKind::Fallback && d.code == expected_code),
                "case `{label}` expected fallback `{expected_code}`, got {:?}",
                res.diagnostics
            );
        }
    }
}
