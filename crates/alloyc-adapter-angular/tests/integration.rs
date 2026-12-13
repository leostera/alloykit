use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind, ProvenanceIndex};
use alloyc_adapter_angular::AngularAdapter;
use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY};
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_sourcemap::SourceMapBuilder;
use oxc_span::SourceType;
use std::process::Command;

fn compile_with_angular(
    source: &str,
    source_map_json: Option<&str>,
    minify: bool,
) -> alloyc_opt::CompileResult {
    let angular = AngularAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&angular];
    compile_bundle(
        source,
        &adapters,
        &CompileOptions {
            file_path: "bundle.mjs",
            source_map_json,
            target: CLOUDFLARE_WORKERD_V8,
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
    provenance: Option<&ProvenanceIndex>,
) -> (String, alloyc_adapter::AdapterResult) {
    let adapter = AngularAdapter;
    let alloc0 = Allocator::default();
    let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
    let ctx0 = AdapterContext {
        source,
        program: &parsed0.program,
        provenance,
        target: &GENERIC_ES_ANY,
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
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let res = adapter.transform(&ctx1);
    let out = apply_text_edits(&normalized, &res.edits);
    assert_valid_js(&out);
    (out, res)
}

fn assert_valid_js(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "Invalid JS produced:\n{code}\nDiagnostics: {:?}",
        parsed.diagnostics
    );
}

#[test]
fn detects_minified_ivy_instructions_via_sourcemap_v3_provenance() {
    // Every single Ivy instruction is mangled to 2-letter names with ZERO `ɵɵ` identifiers in the bundle!
    let lines = [
        "function Dc(d){return Object.freeze(d);}",
        "function Es(i,t){globalThis.__ivy.push([\"es\",i,t]);}",
        "function Tx(i,v){globalThis.__ivy.push([\"tx\",i,v]);}",
        "function Ee(){globalThis.__ivy.push([\"ee\"]);}",
        "function Ad(d){globalThis.__ivy.push([\"ad\",d]);}",
        "function Ti(p,v,s){globalThis.__ivy.push([\"ti\",p,v,s]);}",
        "function Pf(o,f,a){globalThis.__ivy.push([\"pf\",o]);return f(a);}",
        "function Dg(c,m){globalThis.__ivy.push([\"dg\",c,m]);}",
        "export class App {",
        "  static ɵcmp = Dc({",
        "    type: App,",
        "    decls: 2,",
        "    vars: 2,",
        "    template: (r, c) => {",
        "      1 & r && (Es(0, \"div\"), Tx(1), Ee()),",
        "      2 & r && (Ad(1), Ti(\"Hi \", Pf(1, (x) => x + \"!\", \"AOT\"), \"\"));",
        "    }",
        "  });",
        "}",
        "Dg(App, { className: \"App\", lineNumber: 9 });",
    ];
    let code = lines.join("\n");

    let mut sm = SourceMapBuilder::default();
    let ng_src = sm.set_source_and_content("node_modules/@angular/core/fesm2022/core.mjs", "");
    let app_src = sm.set_source_and_content("src/app.component.ts", "");

    let mappings: &[(u32, u32, &str)] = &[
        (0, 9, "ɵɵdefineComponent"),
        (1, 9, "ɵɵelementStart"),
        (2, 9, "ɵɵtext"),
        (3, 9, "ɵɵelementEnd"),
        (4, 9, "ɵɵadvance"),
        (5, 9, "ɵɵtextInterpolate1"),
        (6, 9, "ɵɵpureFunction1"),
        (7, 9, "ɵsetClassDebugInfo"),
    ];
    for &(line, col, orig_name) in mappings {
        let name_id = sm.add_name(orig_name);
        sm.add_token(line, 0, line, 0, Some(ng_src), None);
        sm.add_token(line, col, line, 0, Some(ng_src), Some(name_id));
    }
    for line in 8..lines.len() as u32 {
        sm.add_token(line, 0, line, 0, Some(app_src), None);
    }
    let map_json = sm.into_sourcemap().to_json_string();

    let compiled = compile_with_angular(&code, Some(&map_json), false);
    assert!(compiled.stats.adapter_sites >= 3, "{:?}", compiled.diagnostics);
    let app_slice = &compiled.code[compiled.code.find("export class App").expect("App class")..];
    assert!(app_slice.contains(r#"Tx(1, "Hi AOT!")"#), "{app_slice}");
    assert!(!app_slice.contains("Ti("), "{app_slice}");
    assert!(!app_slice.contains("Pf("), "{app_slice}");
    assert!(!app_slice.contains("Ad("), "{app_slice}");
    assert!(!app_slice.contains("Dg("), "{app_slice}");
    assert!(!app_slice.contains("2 & r"), "{app_slice}");
}

#[test]
fn handles_minified_esbuild_cjs_and_class_expression_bundles() {
    let src = r#"
var i0 = __toESM(require("@angular/core"));
var DeadSvc = class {
  v = 9;
};
DeadSvc.ɵfac = function(t) { return new (t || DeadSvc)(); };
DeadSvc.ɵprov = i0.ɵɵdefineInjectable({ token: DeadSvc, factory: DeadSvc.ɵfac, providedIn: "root" });
var LiveSvc = class {
  label = "prod";
};
LiveSvc.ɵfac = function(t) { return new (t || LiveSvc)(); };
LiveSvc.ɵprov = i0.ɵɵdefineInjectable({ token: LiveSvc, factory: LiveSvc.ɵfac, providedIn: "root" });
export class MinComp {
  svc = (0, i0.ɵɵdirectiveInject)(LiveSvc);
  static ɵcmp = (0, i0.ɵɵdefineComponent)({
    type: MinComp,
    selectors: [["m-c"]],
    decls: 4,
    vars: 3,
    consts: [[1, "btn"], [1, "btn"]],
    template: (r, c) => (
      1 & r && ((0, i0.ɵɵelementStart)(0, "button", 0), (0, i0.ɵɵtext)(1), (0, i0.ɵɵelementEnd)(), (0, i0.ɵɵelement)(2, "span", 1), (0, i0.ɵɵtext)(3)),
      2 & r && ((0, i0.ɵɵadvance)(1), (0, i0.ɵɵtextInterpolate1)("Flag: ", !0, ""), (0, i0.ɵɵadvance)(), (0, i0.ɵɵadvance)(1), (0, i0.ɵɵtextInterpolate)(c.svc.label))
    )
  });
}
(() => (typeof ngDevMode > "u" || ngDevMode) && i0.ɵsetClassDebugInfo(MinComp, { className: "MinComp" }))();
"#;
    let compiled = compile_with_angular(src, None, false);
    assert!(compiled.stats.adapter_sites >= 6, "{:?}", compiled.diagnostics);
    assert!(!compiled.code.contains("DeadSvc"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵsetClassDebugInfo"), "{}", compiled.code);
    assert!(compiled.code.contains(r#"i0.ɵɵtext(1, "Flag: true")"#), "{}", compiled.code);
    assert!(compiled.code.contains("i0.ɵɵadvance(3)"), "{}", compiled.code);
    assert!(compiled.code.contains("i0.ɵɵtext(3)"), "{}", compiled.code);
    assert!(compiled.code.contains("new LiveSvc()"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵɵdirectiveInject(LiveSvc)"), "{}", compiled.code);
}

#[test]
fn folds_pure_functions_0_through_8_and_nested_pure_functions() {
    let src = r#"
import * as i0 from "@angular/core";
const _f0 = () => ["a", "b"];
const _f3 = (a, b, c) => ({ a, b, c });
const _f8 = (a, b, c, d, e, f, g, h) => [a, b, c, d, e, f, g, h];
const _prefix = (s) => "pre-" + s;
const _wrap = (s) => ({ label: s });
export class AllPureFns {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: AllPureFns,
    decls: 1,
    vars: 20,
    template: function(rf, ctx) {
      if (rf & 1) { i0.ɵɵelement(0, "div"); }
      if (rf & 2) {
        i0.ɵɵproperty("p0", i0.ɵɵpureFunction0(0, _f0));
        i0.ɵɵproperty("p3", i0.ɵɵpureFunction3(1, _f3, 1, "two", !1));
        i0.ɵɵproperty("p8", i0.ɵɵpureFunction8(5, _f8, 1, 2, 3, 4, 5, 6, 7, 8));
        i0.ɵɵproperty("nested", i0.ɵɵpureFunction1(14, _wrap, i0.ɵɵpureFunction1(16, _prefix, "ok")));
      }
    }
  });
}
"#;
    let (out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 4, "{:?}\n{out}", res.diagnostics);
    assert!(!out.contains("ɵɵpureFunction0"), "{out}");
    assert!(!out.contains("ɵɵpureFunction3"), "{out}");
    assert!(!out.contains("ɵɵpureFunction8"), "{out}");
    assert!(!out.contains("ɵɵpureFunction1"), "{out}");
    // Nested pureFunction1 evaluated `"pre-ok"` directly into the outer hoisted const!
    assert!(out.contains(r#"("pre-ok")"#), "{out}");
}

#[test]
fn simplifies_property_interpolate_and_coalesces_zero_and_default_advances() {
    let src = r#"
import * as i0 from "@angular/core";
export class PropComp {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: PropComp,
    decls: 3,
    vars: 4,
    template: function(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelement(0, "a");
        i0.ɵɵelement(1, "img");
        i0.ɵɵtext(2);
      }
      if (rf & 2) {
        i0.ɵɵadvance(0);
        i0.ɵɵpropertyInterpolate1("href", "https://", "example.com", "/home");
        i0.ɵɵadvance();
        i0.ɵɵpropertyInterpolateV("alt", ["Logo ", 2025, ""]);
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolateV(["A", "-", "B", "-", "C"]);
      }
    }
  });
}
"#;
    let (out, res) = transform_only(src, None);
    assert!(res.compiled_sites >= 4);
    assert!(
        out.contains(r#"i0.ɵɵproperty("href", "https://example.com/home")"#),
        "{out}"
    );
    assert!(
        out.contains(r#"i0.ɵɵproperty("alt", "Logo 2025")"#),
        "{out}"
    );
    assert!(out.contains(r#"i0.ɵɵtext(2, "A-B-C")"#), "{out}");
    assert!(!out.contains("ɵɵadvance(0)"), "{out}");
    assert!(!out.contains("ɵɵtextInterpolateV"), "{out}");
    assert!(!out.contains("ɵɵpropertyInterpolate1"), "{out}");
    assert!(!out.contains("ɵɵpropertyInterpolateV"), "{out}");
}

#[test]
fn hoists_identical_consts_across_multiple_components() {
    let src = r#"
import * as i0 from "@angular/core";
export class FirstComp {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: FirstComp,
    decls: 1,
    vars: 0,
    consts: [[1, "flex", "gap-2"], ["role", "banner"]],
    template: function(rf, ctx) {
      if (rf & 1) { i0.ɵɵelement(0, "header", 0); }
    }
  });
}
export class SecondComp {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: SecondComp,
    decls: 1,
    vars: 0,
    consts: [[1, "flex", "gap-2"], ["role", "banner"]],
    template: function(rf, ctx) {
      if (rf & 1) { i0.ɵɵelement(0, "header", 0); }
    }
  });
}
"#;
    let (out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 2);
    assert!(
        out.contains(r#"const __ak_ng_consts_0 = [[1,"flex","gap-2"],["role","banner"]];"#),
        "{out}"
    );
    assert_eq!(out.matches("consts: __ak_ng_consts_0").count(), 2, "{out}");
}

#[test]
fn preserves_else_branch_of_ng_dev_mode_and_respects_explicit_dev_mode_enable() {
    let prod_src = r#"
import * as i0 from "@angular/core";
var ngDevMode = false;
export function init() {
  if (typeof ngDevMode === "undefined" || ngDevMode) {
    console.warn("dev only");
  } else {
    return "prod-fast-path";
  }
}
export class C {
  static ɵcmp = i0.ɵɵdefineComponent({ type: C, decls: 0, vars: 0, template: function(rf) {} });
}
"#;
    let (prod_out, prod_res) = transform_only(prod_src, None);
    assert!(prod_res.compiled_sites >= 1);
    assert!(!prod_out.contains("dev only"), "{prod_out}");
    assert!(prod_out.contains("prod-fast-path"), "{prod_out}");

    // When `ngDevMode` is NOT defined as falsy, `typeof ngDevMode === "undefined" || ngDevMode`
    // evaluates to `true` at runtime — generic runtime guards like `assertInInjectionContext`
    // must be preserved, while compiler-only debug metadata (`ɵsetClassMetadata`) is still stripped.
    let undef_src = r#"
import * as i0 from "@angular/core";
export function injectQuery() {
  if (typeof ngDevMode === "undefined" || ngDevMode) {
    i0.assertInInjectionContext(injectQuery);
  }
}
(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassMetadata(C, [], null, null);
})();
export class C {
  static ɵcmp = i0.ɵɵdefineComponent({ type: C, decls: 0, vars: 0, template: function(rf) {} });
}
"#;
    let (undef_out, _) = transform_only(undef_src, None);
    assert!(undef_out.contains("assertInInjectionContext"), "{undef_out}");
    assert!(!undef_out.contains("ɵsetClassMetadata"), "{undef_out}");

    let dev_src = r#"
import * as i0 from "@angular/core";
var ngDevMode = true;
export function check() {
  if (typeof ngDevMode === "undefined" || ngDevMode) {
    assertInvariant();
  }
}
(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassMetadata(C, [], null, null);
})();
export class C {
  static ɵcmp = i0.ɵɵdefineComponent({ type: C, decls: 0, vars: 0, template: function(rf) {} });
}
"#;
    let (dev_out, dev_res) = transform_only(dev_src, None);
    // Explicit `ngDevMode = true` preserves generic dev assertions and emits a fallback diagnostic,
    // while still stripping `ɵsetClassMetadata`.
    assert!(dev_out.contains("assertInvariant()"), "{dev_out}");
    assert!(!dev_out.contains("ɵsetClassMetadata"), "{dev_out}");
    assert!(
        dev_res
            .diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "angular.dev_mode.fallback"),
        "{:?}",
        dev_res.diagnostics
    );
}

#[test]
fn bails_out_cleanly_on_unsafe_services_and_dynamic_control_flow() {
    let src = r#"
import * as i0 from "@angular/core";

class Base {}
class SubSvc extends Base {
  static ɵfac = function(t) { return new (t || SubSvc)(); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: SubSvc, factory: SubSvc.ɵfac, providedIn: "root" });
}
class DestroyableSvc {
  ngOnDestroy() {}
  static ɵfac = function(t) { return new (t || DestroyableSvc)(); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: DestroyableSvc, factory: DestroyableSvc.ɵfac, providedIn: "root" });
}
class DepSvc {
  static ɵfac = function(t) { return new (t || DepSvc)(i0.ɵɵinject(SubSvc)); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: DepSvc, factory: DepSvc.ɵfac, providedIn: "root" });
}
class ThrowingPure {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: ThrowingPure,
    decls: 3,
    vars: 3,
    template: function(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵtext(0);
        i0.ɵɵtext(1);
        i0.ɵɵtext(2);
      }
      if (rf & 2) {
        i0.ɵɵadvance(ctx.offset);
        i0.ɵɵtextInterpolate1("Should NOT fold after dynamic advance", "!", "");
        i0.ɵɵproperty("bad", i0.ɵɵpureFunction1(0, (x) => { throw new Error(x); }, "boom"));
      }
    }
  });
}
export class Consumer {
  a = i0.ɵɵinject(SubSvc);
  b = i0.ɵɵinject(DestroyableSvc);
  c = i0.ɵɵinject(DepSvc);
  t = ThrowingPure;
}
"#;
    let (out, res) = transform_only(src, None);
    assert_eq!(res.compiled_sites, 0, "{out}");
    assert!(out.contains("i0.ɵɵinject(SubSvc)"), "{out}");
    assert!(out.contains("i0.ɵɵinject(DestroyableSvc)"), "{out}");
    assert!(out.contains("i0.ɵɵinject(DepSvc)"), "{out}");
    assert!(out.contains("Should NOT fold after dynamic advance"), "{out}");
    assert!(out.contains("ɵɵpureFunction1"), "{out}");
    let fallback_codes: Vec<&str> = res
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::Fallback)
        .map(|d| d.code.as_str())
        .collect();
    assert!(fallback_codes.contains(&"angular.di.fallback"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"angular.template.fallback"), "{fallback_codes:?}");
    assert!(fallback_codes.contains(&"angular.pure_fn.fallback"), "{fallback_codes:?}");
}

#[test]
fn proves_slot_index_preservation_and_runtime_equivalence_in_node() {
    // End-to-end runtime equivalence test: execute BOTH the original Ivy bundle AND the
    // `alloyc_opt::compile_bundle`-optimized (and minified!) bundle against a faithful
    // Ivy LView/TView runtime simulator in Node.js and assert bit-for-bit identical output!
    let app_bundle = r#"
const _c0 = (a, b) => ({ theme: a, size: b });
const _c1 = (name) => "Hello, " + name + "!";

class AppConfigService {
  prefix = "[APP]";
  count = 0;
  nextId() { return ++this.count; }
  static ɵfac = function AppConfigService_Factory(t) { return new (t || AppConfigService)(); };
  static ɵprov = i0.ɵɵdefineInjectable({
    token: AppConfigService,
    factory: AppConfigService.ɵfac,
    providedIn: "root"
  });
}

class DeadTelemetryService {
  enabled = true;
  static ɵfac = function DeadTelemetryService_Factory(t) { return new (t || DeadTelemetryService)(); };
  static ɵprov = i0.ɵɵdefineInjectable({
    token: DeadTelemetryService,
    factory: DeadTelemetryService.ɵfac,
    providedIn: "root"
  });
}

export class DashboardComponent {
  cfg1 = i0.ɵɵinject(AppConfigService);
  cfg2 = i0.ɵɵdirectiveInject(AppConfigService);
  user = "Leo";
  static ɵcmp = i0.ɵɵdefineComponent({
    type: DashboardComponent,
    selectors: [["app-dash"]],
    decls: 6,
    vars: 6,
    consts: [[1, "box"], [1, "box"]],
    template: function DashboardComponent_Template(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelementStart(0, "section", 0);
        i0.ɵɵtext(1);
        i0.ɵɵelementEnd();
        i0.ɵɵelementStart(2, "p", 1);
        i0.ɵɵtext(3);
        i0.ɵɵelementEnd();
        i0.ɵɵelementStart(4, "span");
        i0.ɵɵtext(5);
        i0.ɵɵelementEnd();
      }
      if (rf & 2) {
        i0.ɵɵproperty("opts", i0.ɵɵpureFunction2(3, _c0, "dark", 14));
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolate(i0.ɵɵpureFunction1(5, _c1, "World"));
        i0.ɵɵadvance(1);
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolate1("Version ", 19, ".0");
        i0.ɵɵadvance(2);
        i0.ɵɵtextInterpolate1("User: ", ctx.user, "");
      }
    }
  });
}

(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassMetadata(DashboardComponent, [], null, null);
})();
(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassDebugInfo(DashboardComponent, { className: "DashboardComponent", filePath: "dash.ts", lineNumber: 1 });
})();
"#;

    let compiled = compile_with_angular(app_bundle, None, true);
    assert!(compiled.stats.adapter_sites >= 6, "{:?}", compiled.diagnostics);
    assert!(!compiled.code.contains("DeadTelemetryService"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵsetClassDebugInfo"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵsetClassMetadata"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵɵpureFunction2"), "{}", compiled.code);
    assert!(!compiled.code.contains("ɵɵpureFunction1"), "{}", compiled.code);

    // Strip `export ` so both versions can run inside an isolated function in Node.js
    let orig_body = app_bundle.replace("export class", "class");
    let opt_body = compiled.code.replace("export class", "class");

    let runner = format!(
        r#"
function runIvy(factoryFn) {{
  const singletons = new Map();
  let lView = [];
  let selectedIndex = 0;
  let props = {{}};
  let pureCalls = 0;

  const i0 = {{
    ɵɵdefineInjectable(def) {{ return def; }},
    ɵɵdefineComponent(def) {{ return def; }},
    ɵɵinject(tok) {{
      if (!singletons.has(tok)) singletons.set(tok, tok.ɵprov.factory());
      return singletons.get(tok);
    }},
    ɵɵdirectiveInject(tok) {{ return this.ɵɵinject(tok); }},
    ɵɵelementStart(idx, tag, constsIdx) {{
      lView[idx] = {{ kind: "el", tag, constsIdx }};
    }},
    ɵɵelementEnd() {{}},
    ɵɵelement(idx, tag, constsIdx) {{
      lView[idx] = {{ kind: "el", tag, constsIdx }};
    }},
    ɵɵtext(idx, value = "") {{
      lView[idx] = {{ kind: "text", value }};
    }},
    ɵɵadvance(delta = 1) {{
      selectedIndex += delta;
    }},
    ɵɵtextInterpolate(v0) {{
      lView[selectedIndex].value = v0 == null ? "" : String(v0);
    }},
    ɵɵtextInterpolate1(p, v0, s = "") {{
      lView[selectedIndex].value = p + (v0 == null ? "" : String(v0)) + s;
    }},
    ɵɵproperty(name, val) {{
      props[selectedIndex + ":" + name] = val;
    }},
    ɵɵpureFunction1(slot, fn, a) {{ pureCalls++; return fn(a); }},
    ɵɵpureFunction2(slot, fn, a, b) {{ pureCalls++; return fn(a, b); }},
    ɵsetClassMetadata() {{}},
    ɵsetClassDebugInfo() {{}},
  }};

  const DashboardComponent = factoryFn(i0);
  const inst = new DashboardComponent();
  const def = DashboardComponent.ɵcmp;

  // Creation pass (rf = 1)
  selectedIndex = 0;
  def.template(1, inst);
  const afterCreateSlots = lView.map((n, i) => [i, n.kind, n.tag ?? null, n.constsIdx ?? null]);

  // First update pass (rf = 2)
  selectedIndex = 0;
  def.template(2, inst);
  const snap1 = JSON.stringify({{ lView, props, consts: def.consts, decls: def.decls }});

  // Second update pass with mutated dynamic property
  inst.user = "Alice";
  selectedIndex = 0;
  def.template(2, inst);
  const snap2 = JSON.stringify({{ lView, props, consts: def.consts, decls: def.decls }});

  return {{
    sameSingleton: inst.cfg1 === inst.cfg2,
    ids: [inst.cfg1.nextId(), inst.cfg2.nextId()],
    afterCreateSlots,
    snap1,
    snap2,
    pureCalls,
  }};
}}

const orig = runIvy(new Function("i0", {orig_json} + "\nreturn DashboardComponent;"));
const opt = runIvy(new Function("i0", {opt_json} + "\nreturn DashboardComponent;"));

if (!orig.sameSingleton || !opt.sameSingleton) throw new Error("singleton identity mismatch");
if (JSON.stringify(orig.ids) !== JSON.stringify(opt.ids)) throw new Error("singleton state mismatch");
if (JSON.stringify(orig.afterCreateSlots) !== JSON.stringify(opt.afterCreateSlots)) {{
  throw new Error("slot index mismatch:\norig=" + JSON.stringify(orig.afterCreateSlots) + "\nopt=" + JSON.stringify(opt.afterCreateSlots));
}}
if (orig.snap1 !== opt.snap1) throw new Error("snap1 mismatch:\norig=" + orig.snap1 + "\nopt=" + opt.snap1);
if (orig.snap2 !== opt.snap2) throw new Error("snap2 mismatch:\norig=" + orig.snap2 + "\nopt=" + opt.snap2);
if (!(orig.pureCalls === 4 && opt.pureCalls === 0)) {{
  throw new Error("expected pureCalls 4 -> 0, got orig=" + orig.pureCalls + " opt=" + opt.pureCalls);
}}
console.log("EQUIVALENT_OK");
"#,
        orig_json = serde_json::to_string(&orig_body).unwrap(),
        opt_json = serde_json::to_string(&opt_body).unwrap(),
    );

    let output = Command::new("node")
        .args(["-e", &runner])
        .output()
        .expect("node should execute runtime equivalence test");
    assert!(
        output.status.success(),
        "Node equivalence check failed!\nstdout: {}\nstderr: {}\nopt code:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        compiled.code
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("EQUIVALENT_OK"));
}
