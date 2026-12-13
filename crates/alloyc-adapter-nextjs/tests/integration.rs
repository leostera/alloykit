//! Comprehensive integration, soundness, target-specialization, and live Node.js
//! runtime-equivalence tests for `alloyc-adapter-nextjs`.

use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_adapter_nextjs::NextjsAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_sourcemap::SourceMapBuilder;
use oxc_span::SourceType;
use std::process::Command;

fn compile_with_nextjs(
    source: &str,
    target: alloyc_air::TargetProfile,
    source_map_json: Option<&str>,
    minify: bool,
) -> alloyc_opt::CompileResult {
    let nextjs = NextjsAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&nextjs];
    compile_bundle(
        source,
        &adapters,
        &CompileOptions {
            file_path: "route.mjs",
            source_map_json,
            target,
            enable_adapters: true,
            enable_const_fold: true,
            minify,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle should succeed")
}

fn transform_only(
    source: &str,
    target: &alloyc_air::TargetProfile,
    provenance: Option<&ProvenanceIndex>,
) -> (String, alloyc_adapter::AdapterResult) {
    let adapter = NextjsAdapter;
    let alloc0 = Allocator::default();
    let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
    assert!(
        parsed0.diagnostics.is_empty(),
        "input parse error: {:?}",
        parsed0.diagnostics
    );
    let ctx0 = AdapterContext {
        source,
        program: &parsed0.program,
        provenance,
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
        provenance: if norm.is_empty() { provenance } else { None },
        target,
    };
    let res = adapter.transform(&ctx1);
    let out = apply_text_edits(&normalized, &res.edits);
    assert_valid_esm(&out);
    (out, res)
}

fn assert_valid_esm(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "generated JS failed to parse: {:?}\n{code}",
        parsed.diagnostics
    );
}

#[test]
fn erases_bundled_minified_next_server_runtime_via_full_pipeline() {
    // Simulates esbuild / OpenNext / Webpack minified output bundling `next/server`
    let bundled = r#"
var Rc=class{constructor(e){this._m=new Map}set(e,t){this._m.set(e,t)}};
var Nu=class{constructor(e){this.url=new URL(e)}get pathname(){return this.url.pathname}get searchParams(){return this.url.searchParams}};
var Nr=class extends Response{constructor(e,t){super(e,t);this.cookies=new Rc(this.headers)}static json(e,t){const r=new Headers(t?.headers);if(!r.has("content-type"))r.set("content-type","application/json");return new Nr(JSON.stringify(e),{...t,headers:r})}static redirect(e,t){const r=typeof t==="number"?t:t?.status??307;const n=new Headers(typeof t==="object"?t?.headers:void 0);n.set("location",typeof e==="string"?new URL(e).href:e.href);return new Nr(null,{status:r,headers:n})}static next(e){const r=new Headers(e?.headers);r.set("x-middleware-next","1");return new Nr(null,{status:200,headers:r})}static rewrite(e,t){const r=new Headers(t?.headers);r.set("x-middleware-rewrite",typeof e==="string"?new URL(e).href:e.href);return new Nr(null,{status:200,headers:r})}},GET=()=>Nr.json({status:"healthy",uptime:1}),middleware=(e)=>{const t=e.nextUrl.pathname;if(t==="/legacy")return Nr.redirect("https://example.com/v2",308);if(t.startsWith("/beta/"))return Nr.rewrite(new URL("/v2",e.url));const r=Nr.next();r.headers.set("x-edge","alloy");return r};
export{GET,middleware};
"#;

    let res = compile_with_nextjs(bundled, CLOUDFLARE_WORKERD_V8, None, true);
    assert_valid_esm(&res.code);
    assert!(res.stats.adapter_sites >= 5);
    assert!(res.stats.erased_packages.contains(&"next/server".to_string()));
    assert!(
        res.stats.deleted_library_statements >= 3,
        "expected bundled ResponseCookies/NextURL/NextResponse classes to be deleted, got {}",
        res.stats.deleted_library_statements
    );
    // Bundled NextResponse / ResponseCookies / NextURL classes completely gone!
    assert!(!res.code.contains("this.cookies=new"));
    assert!(!res.code.contains("nextUrl"));
    // Pre-serialized static JSON payload for GET (oxc minifier may use backticks/single quotes)
    assert!(!res.code.contains("JSON.stringify"));
    assert!(
        res.code.contains(r#"{"status":"healthy","uptime":1}"#)
            || res.code.contains(r#"\"status\":\"healthy\""#),
        "expected pre-serialized static JSON in minified output:\n{}",
        res.code
    );
}

#[test]
fn detects_minified_next_response_via_sourcemap_v3_provenance() {
    let code = "class Z extends Response{static json(a){return new Response(JSON.stringify(a))}}\nexport function GET(){return Z.json({fromMap:true});}\n";
    let mut b = SourceMapBuilder::default();
    b.set_file("bundle.mjs");
    let next_sid = b.add_source_and_content(
        "node_modules/next/dist/server/web/spec-extension/response.js",
        "export class NextResponse extends Response {}",
    );
    let user_sid = b.add_source_and_content(
        "app/api/health/route.ts",
        "export function GET() { return NextResponse.json({ fromMap: true }); }",
    );
    let name_id = b.add_name("NextResponse");
    // Line 0, col 6 is `Z`
    b.add_token(0, 6, 0, 13, Some(next_sid), Some(name_id));
    b.add_token(1, 0, 0, 0, Some(user_sid), None);
    let map_json = b.into_sourcemap().to_json_string();

    let prov = ProvenanceIndex::from_json_str(code, &map_json).expect("valid sourcemap");
    let (out, res) = transform_only(code, &CLOUDFLARE_WORKERD_V8, Some(&prov));
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("next"));
    assert!(out.contains(r#"\"fromMap\":true"#));
    assert!(!out.contains("Z.json"));
}

#[test]
fn compiles_dense_pathname_dispatch_for_workerd_and_bun() {
    let mut branches = Vec::new();
    for i in 0..16 {
        let kw = if i == 0 { "if" } else { "else if" };
        branches.push(format!(
            "{kw} (req.nextUrl.pathname === \"/r{i}\") {{ return NextResponse.json({{ route: {i} }}); }}"
        ));
    }
    let src = format!(
        r#"
import {{ NextResponse }} from "next/server";
export function middleware(req) {{
  {}
  else {{ return NextResponse.next(); }}
}}
"#,
        branches.join(" ")
    );

    let (wd_out, wd_res) = transform_only(&src, &CLOUDFLARE_WORKERD_V8, None);
    assert!(wd_res.erased_packages.contains("next/server"));
    assert!(wd_out.contains("new Map(["));
    assert!(!wd_out.contains("req.nextUrl"));
    assert!(wd_res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "nextjs.pathname_dispatch.compiled"));

    let (bun_out, bun_res) = transform_only(&src, &OVEN_BUN_JSC, None);
    assert!(bun_res.erased_packages.contains("next/server"));
    assert!(bun_out.contains("switch(") && !bun_out.contains("new Map(["));
    assert!(!bun_out.contains("req.nextUrl"));
}

#[test]
fn compiles_static_middleware_config_matcher_and_bails_on_complex_regex() {
    let static_src = r#"
import { NextResponse } from "next/server";
const API = "/api";
export const config = {
  matcher: [
    "/admin",
    `${API}/:path*`,
    { source: "/dashboard/:path+" },
    "/users/:id/settings",
  ],
};
export const matchesPath = getMiddlewareRouteMatcher(config.matcher);
export function middleware(req) {
  return NextResponse.next();
}
"#;
    let (out, res) = transform_only(static_src, &CLOUDFLARE_WORKERD_V8, None);
    assert!(out.contains("function __ak_next_match(p)"));
    assert!(out.contains("export const matchesPath = __ak_next_match;"));
    // `export const config` preserved intact for Next.js runtime manifest!
    assert!(out.contains("export const config ="));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "nextjs.matcher.compiled"));

    // Complex negative lookahead regex -> fallback diagnostic
    let regex_src = r#"
export const config = {
  matcher: ["/((?!api|_next/static|_next/image|favicon.ico).*)"],
};
"#;
    let (_out2, res2) = transform_only(regex_src, &CLOUDFLARE_WORKERD_V8, None);
    assert!(res2
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "nextjs.matcher_complex.fallback"));

    // i18n locale matcher option -> i18n fallback diagnostic
    let locale_src = r#"
export const config = {
  matcher: [{ source: "/about", locale: false }],
};
"#;
    let (_out3, res3) = transform_only(locale_src, &CLOUDFLARE_WORKERD_V8, None);
    assert!(res3
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "nextjs.i18n_basepath.fallback"));
}

#[test]
fn folds_static_metadata_viewport_and_generate_metadata() {
    let src = r##"
const SITE = { name: "AlloyKit", theme: "#0ea5e9" };
const BASE_META = { generator: "Next.js", robots: "index, follow" };

export const metadata = {
  ...BASE_META,
  title: `${SITE.name} — Docs`,
  openGraph: { siteName: SITE.name },
};

export const viewport = {
  themeColor: SITE.theme,
  width: "device-width",
};

export function generateMetadata() {
  return { title: `${SITE.name} Home`, version: 1 };
}
"##;
    let (out, res) = transform_only(src, &GENERIC_ES_ANY, None);
    assert_eq!(res.compiled_sites, 3);
    assert!(out.contains(r##""title":"AlloyKit — Docs""##));
    assert!(out.contains(r##""robots":"index, follow""##));
    assert!(out.contains(r##""themeColor":"#0ea5e9""##));
    assert!(out.contains(r##""title":"AlloyKit Home""##));
    assert_eq!(
        res.diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Compiled && d.code == "nextjs.metadata.folded")
            .count(),
        3
    );
}

#[test]
fn preserves_next_headers_navigation_cache_while_lowering_next_response() {
    let src = r#"
import { NextResponse } from "next/server";
import { cookies, headers } from "next/headers";
import { notFound, redirect } from "next/navigation";
import { revalidateTag } from "next/cache";

export async function POST(req) {
  const hdrs = await headers();
  const ck = await cookies();
  if (!hdrs.get("authorization")) notFound();
  if (!ck.get("session")) redirect("/login");
  revalidateTag("posts");
  return NextResponse.json({ revalidated: true }, { status: 202 });
}
"#;
    let (out, res) = transform_only(src, &CLOUDFLARE_WORKERD_V8, None);
    assert_eq!(res.compiled_sites, 1);
    assert!(res.erased_packages.contains("next/server"));
    assert!(!out.contains("next/server"));
    // Non-erased Next.js server-context modules stay 100% intact!
    assert!(out.contains("from \"next/headers\""));
    assert!(out.contains("from \"next/navigation\""));
    assert!(out.contains("from \"next/cache\""));
    assert!(out.contains("status:202"));
    assert!(out.contains(r#"\"revalidated\":true"#));
}

#[test]
fn respects_prefix_hygiene_and_additional_soundness_bailouts() {
    let prefix_src = r#"
import { NextResponse } from "next/server";
const __ak_next_path = "user-var";
const __ak_next_i0 = "user-init";
export function GET(req) {
  return NextResponse.json({ a: __ak_next_path, b: __ak_next_i0, p: req.nextUrl.pathname });
}
"#;
    let (out, res) = transform_only(prefix_src, &CLOUDFLARE_WORKERD_V8, None);
    assert!(res.compiled_sites >= 2);
    assert!(out.contains("__ak_next_0_path"));
    assert!(out.contains("__ak_next_0_i0"));

    // Bailout cases: chained cookies, nextConfig, mutable binding, escaped response, invalid redirect
    let bailouts = [
        (
            "chained cookies",
            "nextjs.cookies.fallback",
            r#"import { NextResponse } from "next/server";
export function GET() { return NextResponse.next().cookies.set("a", "b"); }"#,
        ),
        (
            "nextConfig in init",
            "nextjs.next_config.fallback",
            r#"import { NextResponse } from "next/server";
export function GET() { return NextResponse.json({ ok: true }, { nextConfig: { basePath: "/sub" } }); }"#,
        ),
        (
            "mutable NextResponse",
            "nextjs.mutable_binding.fallback",
            r#"import { NextResponse as NR } from "next/server";
let MyNR = NR;
MyNR = { json: () => new Response("custom") };
export function GET() { return MyNR.json({ ok: true }); }"#,
        ),
        (
            "escaped response passed to helper",
            "nextjs.response_escape.fallback",
            r#"import { NextResponse } from "next/server";
function decorate(r) { r.cookies.set("x", "1"); return r; }
export function GET() { const res = NextResponse.json({ ok: true }); return decorate(res); }"#,
        ),
        (
            "relative redirect URL",
            "nextjs.invalid_redirect_url.fallback",
            r#"import { NextResponse } from "next/server";
export function GET() { return NextResponse.redirect("/login"); }"#,
        ),
        (
            "invalid redirect status",
            "nextjs.invalid_redirect_status.fallback",
            r#"import { NextResponse } from "next/server";
export function GET() { return NextResponse.redirect("https://example.com/login", 200); }"#,
        ),
        (
            "nextUrl.clone()",
            "nextjs.nexturl_clone.fallback",
            r#"import { NextResponse } from "next/server";
export function middleware(req) { const u = req.nextUrl.clone(); u.pathname = "/b"; return NextResponse.rewrite(u); }"#,
        ),
    ];

    for (label, code, src) in bailouts {
        let (_o, r) = transform_only(src, &CLOUDFLARE_WORKERD_V8, None);
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == code),
            "case `{label}` expected fallback `{code}`, got {:?}",
            r.diagnostics
        );
        assert!(
            !r.erased_packages.contains("next/server") || label == "nextUrl.clone()",
            "case `{label}` must not erase next/server when NextResponse fell back"
        );
    }
}

#[test]
fn runtime_equivalence_oracle_in_nodejs() {
    // Skip gracefully only if `node` is unavailable in the environment
    let has_node = Command::new("node")
        .arg("-v")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_node {
        return;
    }

    // Build a realistic Next.js bundled module with NextResponse, Route Handlers, Middleware,
    // config.matcher, query param scalarization, header chains, rewrites, redirects, & 10-arm dispatch!
    let mut dispatch_arms = Vec::new();
    for i in 0..10 {
        let kw = if i == 0 { "if" } else { "else if" };
        dispatch_arms.push(format!(
            "{kw} (pathname === \"/d/{i}\") {{ return NextResponse.json({{ arm: {i} }}); }}"
        ));
    }

    let user_bundle = format!(
        r#"
class ResponseCookies {{
  constructor(h) {{ this._h = h; }}
  set(k, v) {{ this._h.append("set-cookie", k + "=" + v); }}
}}
class NextResponse extends Response {{
  constructor(body, init) {{
    super(body, init);
    this.cookies = new ResponseCookies(this.headers);
  }}
  static json(body, init) {{
    const headers = new Headers(init?.headers);
    if (!headers.has("content-type")) headers.set("content-type", "application/json");
    return new NextResponse(JSON.stringify(body), {{
      status: init?.status ?? 200,
      statusText: init?.statusText,
      headers,
    }});
  }}
  static redirect(url, init) {{
    const status = typeof init === "number" ? init : (init?.status ?? 307);
    const headers = new Headers(typeof init === "object" ? init?.headers : undefined);
    headers.set("location", typeof url === "string" ? new URL(url).href : url.href);
    return new NextResponse(null, {{ status, headers }});
  }}
  static next(init) {{
    const headers = new Headers(init?.headers);
    headers.set("x-middleware-next", "1");
    if (init?.request?.headers) {{
      const reqH = new Headers(init.request.headers);
      const keys = [];
      reqH.forEach((v, k) => {{
        keys.push(k);
        headers.set("x-middleware-request-" + k, v);
      }});
      headers.set("x-middleware-override-headers", keys.join(","));
    }}
    return new NextResponse(null, {{ status: init?.status ?? 200, headers }});
  }}
  static rewrite(dest, init) {{
    const headers = new Headers(init?.headers);
    headers.set("x-middleware-rewrite", typeof dest === "string" ? new URL(dest).href : dest.href);
    return new NextResponse(null, {{ status: init?.status ?? 200, headers }});
  }}
}}

function getMiddlewareRouteMatcher(matchers) {{
  return (p) => matchers.some((m) => {{
    if (m === "/admin") return p === "/admin";
    if (m === "/api/:path*") return p === "/api" || p.startsWith("/api/");
    if (m === "/dashboard/:path+") return p.startsWith("/dashboard/") && p.length > "/dashboard/".length;
    if (m === "/users/:id/settings") {{
      const s = p.slice(1).split("/");
      return s.length === 3 && s[0] === "users" && s[1].length > 0 && s[2] === "settings";
    }}
    return false;
  }});
}}

const APP_VER = "3.0.0";
export const config = {{
  matcher: ["/admin", "/api/:path*", "/dashboard/:path+", "/users/:id/settings"],
}};
export const matchesPath = getMiddlewareRouteMatcher(config.matcher);

export function GET(req) {{
  const q = req.nextUrl.searchParams.get("q");
  const hasFlag = req.nextUrl.searchParams.has("flag");
  const search = req.nextUrl.search;
  if (req.nextUrl.pathname === "/health") {{
    return NextResponse.json({{ ok: true, ver: APP_VER }}, {{ status: 200, headers: {{ "x-static": "yes" }} }});
  }}
  return NextResponse.json(
    {{ path: req.nextUrl.pathname, q, hasFlag, search, href: req.nextUrl.href }},
    {{ status: 201, headers: {{ "x-seen": req.nextUrl.pathname }} }}
  );
}}

export function middleware(req) {{
  const {{ pathname }} = req.nextUrl;
  if (pathname === "/go-default") {{
    return NextResponse.redirect("https://example.com/dest");
  }}
  if (pathname === "/go-perm") {{
    return NextResponse.redirect(new URL("/moved", req.url), 301);
  }}
  if (pathname === "/rewrite-me") {{
    return NextResponse.rewrite(new URL("/internal/target", req.url));
  }}
  if (pathname === "/override-req") {{
    const reqHdrs = new Headers(req.headers);
    reqHdrs.set("x-injected", "42");
    return NextResponse.next({{ request: {{ headers: reqHdrs }} }});
  }}
  if (pathname === "/chain") {{
    const res = NextResponse.next();
    res.headers.set("x-one", "1");
    res.headers.set("x-two", "2");
    return res;
  }}
  if (pathname === "/cond") {{
    const res = NextResponse.next();
    if (req.nextUrl.searchParams.get("add") === "1") {{
      res.headers.set("x-cond", "added");
    }}
    return res;
  }}
  {}
  else {{
    return NextResponse.next();
  }}
}}
"#,
        dispatch_arms.join(" ")
    );

    let compiled = compile_with_nextjs(&user_bundle, CLOUDFLARE_WORKERD_V8, None, false);
    assert_valid_esm(&compiled.code);
    assert!(compiled.stats.erased_packages.contains(&"next/server".to_string()));
    assert!(!compiled.code.contains("ResponseCookies"));

    let tmp_dir = std::env::temp_dir().join(format!("alloyc-nextjs-eq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");
    let orig_path = tmp_dir.join("orig.mjs");
    let comp_path = tmp_dir.join("comp.mjs");
    let runner_path = tmp_dir.join("verify.mjs");

    std::fs::write(&orig_path, &user_bundle).expect("write orig");
    std::fs::write(&comp_path, &compiled.code).expect("write comp");

    let runner = r#"
import assert from "node:assert/strict";
import * as orig from "./orig.mjs";
import * as comp from "./comp.mjs";

function makeReq(url, headers = {}) {
  const req = new Request(url, { headers });
  Object.defineProperty(req, "nextUrl", { value: new URL(url) });
  return req;
}

async function snapshot(res) {
  const headers = [...res.headers.entries()].sort((a, b) => a[0].localeCompare(b[0]));
  const body = await res.text();
  return { status: res.status, headers, body };
}

// 1. GET Route Handler (static JSON, dynamic JSON, query params, missing, empty, encoded, dot-segments)
const getUrls = [
  "https://example.com/health",
  "https://example.com/items?q=hello+world&flag=",
  "https://example.com/items?q=%E2%9C%93",
  "https://example.com/items",
  "https://example.com/items?",
  "https://example.com/a/../health",
];
for (const u of getUrls) {
  const a = await snapshot(orig.GET(makeReq(u)));
  const b = await snapshot(comp.GET(makeReq(u)));
  assert.deepEqual(b, a, `GET mismatch for ${u}`);
}

// 2. Middleware (redirect 307/301, rewrite, request header override, folded chain, conditional mutation isolation, 10-arm dispatch)
const mwCases = [
  ["https://example.com/go-default", {}],
  ["https://example.com/go-perm", {}],
  ["https://example.com/rewrite-me", {}],
  ["https://example.com/override-req", { "x-orig": "yes" }],
  ["https://example.com/chain", {}],
  ["https://example.com/cond?add=1", {}],
  ["https://example.com/cond?add=0", {}], // verifies hoisted headers were NOT mutated by previous request!
  ["https://example.com/d/0", {}],
  ["https://example.com/d/7", {}],
  ["https://example.com/d/9", {}],
  ["https://example.com/other", {}],
];
for (const [u, h] of mwCases) {
  const a = await snapshot(orig.middleware(makeReq(u, h)));
  const b = await snapshot(comp.middleware(makeReq(u, h)));
  assert.deepEqual(b, a, `middleware mismatch for ${u}`);
}

// 3. Compiled zero-RegExp config.matcher equivalence
const matchPaths = [
  "/admin",
  "/admin/extra",
  "/api",
  "/api/v1/users",
  "/apiv2",
  "/dashboard",
  "/dashboard/",
  "/dashboard/stats",
  "/users/42/settings",
  "/users//settings",
  "/users/42/profile",
  "/",
];
for (const p of matchPaths) {
  assert.equal(comp.matchesPath(p), orig.matchesPath(p), `matcher mismatch for ${p}`);
}

console.log("ALL_NEXTJS_EQUIVALENCE_CHECKS_PASSED");
"#;
    std::fs::write(&runner_path, runner).expect("write runner");

    let output = Command::new("node")
        .arg(&runner_path)
        .current_dir(&tmp_dir)
        .output()
        .expect("run node equivalence oracle");

    let _ = std::fs::remove_dir_all(&tmp_dir);

    assert!(
        output.status.success(),
        "Node.js runtime equivalence test FAILED!\nstdout:\n{}\nstderr:\n{}\ncompiled:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        compiled.code
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("ALL_NEXTJS_EQUIVALENCE_CHECKS_PASSED")
    );
}
