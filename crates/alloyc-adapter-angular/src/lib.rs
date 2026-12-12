//! Post-bundle Angular Ivy AOT adapter (`AngularAdapter`) for `alloyc`.
//!
//! All Angular Ivy IR (`ir`), Oxc AST detection & static analysis (`analyze`), and
//! JS lowering (`codegen`) live strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{
    analyze_angular_module, compute_pre_normalize_edits, detect_angular_bindings,
};
use crate::codegen::lower_angular_module;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_mir::{pick_safe_prefix, TextEdit};

/// Post-bundle Angular Ivy AOT adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AngularAdapter;

impl BundleAdapter for AngularAdapter {
    fn name(&self) -> &'static str {
        "angular"
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        compute_pre_normalize_edits(ctx)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bindings = detect_angular_bindings(ctx);
        if bindings.is_empty() {
            return AdapterResult::default();
        }

        let safe_prefix = pick_safe_prefix(ctx.source, "__ak_ng");
        let ir = analyze_angular_module(ctx, &bindings, &safe_prefix);
        let emitted = lower_angular_module(ctx.source, &ir);

        AdapterResult {
            edits: emitted.edits,
            compiled_sites: emitted.compiled_sites,
            // Angular Ivy components continue to invoke `@angular/core` runtime instructions,
            // so we never wholesale-erase `@angular/core` from the bundle.
            erased_packages: Default::default(),
            erasure_init_markers: Vec::new(),
            erasure_decl_markers: Vec::new(),
            diagnostics: emitted.diagnostics,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_adapter::{DiagnosticKind, ProvenanceIndex};
    use alloyc_air::target::{CLOUDFLARE_WORKERD_V8, GENERIC_ES_ANY};
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    fn run_adapter(
        source: &str,
        provenance: Option<&ProvenanceIndex>,
    ) -> (String, AdapterResult) {
        let adapter = AngularAdapter;
        let alloc0 = Allocator::default();
        let parsed0 = Parser::new(&alloc0, source, SourceType::mjs()).parse();
        let ctx0 = AdapterContext {
            source,
            program: &parsed0.program,
            provenance,
            target: &GENERIC_ES_ANY,
        };
        let norm_edits = adapter.pre_normalize(&ctx0);
        let normalized = if norm_edits.is_empty() {
            source.to_string()
        } else {
            apply_text_edits(source, &norm_edits)
        };

        let alloc1 = Allocator::default();
        let parsed1 = Parser::new(&alloc1, &normalized, SourceType::mjs()).parse();
        let ctx1 = AdapterContext {
            source: &normalized,
            program: &parsed1.program,
            provenance: if norm_edits.is_empty() {
                provenance
            } else {
                None
            },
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
            "Generated invalid JS:\n{code}\nDiagnostics: {:?}",
            parsed.diagnostics
        );
    }

    #[test]
    fn non_angular_bundle_is_untouched() {
        let src = r#"export const sum = (a, b) => a + b;"#;
        let (out, res) = run_adapter(src, None);
        assert_eq!(out, src);
        assert_eq!(res.compiled_sites, 0);
        assert!(res.edits.is_empty());
        assert!(res.diagnostics.is_empty());
    }

    #[test]
    fn folds_static_text_interpolation_and_eliminates_dead_update_block() {
        let src = r#"
import * as i0 from "@angular/core";
export class HelloComponent {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: HelloComponent,
    selectors: [["app-hello"]],
    decls: 2,
    vars: 1,
    template: function HelloComponent_Template(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelementStart(0, "h1");
        i0.ɵɵtext(1);
        i0.ɵɵelementEnd();
      }
      if (rf & 2) {
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolate1("Hello, ", "World", "!");
      }
    }
  });
}
"#;
        let (out, res) = run_adapter(src, None);
        assert!(res.compiled_sites >= 2);
        assert!(out.contains(r#"i0.ɵɵtext(1, "Hello, World!")"#), "{out}");
        assert!(!out.contains("ɵɵtextInterpolate1"), "{out}");
        assert!(!out.contains("rf & 2"), "{out}");
        assert!(out.contains(r#"i0.ɵɵelementStart(0, "h1")"#), "{out}");
    }

    #[test]
    fn coalesces_advances_and_preserves_slot_indices_with_mixed_static_and_dynamic() {
        let src = r#"
import * as i0 from "@angular/core";
export class MixedComponent {
  name = "Angular";
  static ɵcmp = i0.ɵɵdefineComponent({
    type: MixedComponent,
    selectors: [["app-mixed"]],
    decls: 5,
    vars: 2,
    template: function MixedComponent_Template(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelementStart(0, "div");
        i0.ɵɵtext(1);
        i0.ɵɵelementEnd();
        i0.ɵɵpipe(2, "uppercase");
        i0.ɵɵelementStart(3, "span");
        i0.ɵɵtext(4);
        i0.ɵɵelementEnd();
      }
      if (rf & 2) {
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolate1("Static: ", 42, "!");
        i0.ɵɵadvance(1);
        i0.ɵɵadvance(2);
        i0.ɵɵtextInterpolate(i0.ɵɵpipeBind1(2, 1, ctx.name));
      }
    }
  });
}
"#;
        let (out, res) = run_adapter(src, None);
        assert!(res.compiled_sites >= 2);
        // Slot indices 0, 1, 2, 3, 4 are all strictly preserved!
        assert!(out.contains(r#"i0.ɵɵelementStart(0, "div")"#), "{out}");
        assert!(out.contains(r#"i0.ɵɵtext(1, "Static: 42!")"#), "{out}");
        assert!(out.contains(r#"i0.ɵɵpipe(2, "uppercase")"#), "{out}");
        assert!(out.contains(r#"i0.ɵɵelementStart(3, "span")"#), "{out}");
        assert!(out.contains("i0.ɵɵtext(4)"), "{out}");
        // Consecutive advances 1 + 1 + 2 = 4 coalesced!
        assert!(out.contains("i0.ɵɵadvance(4)"), "{out}");
        assert!(out.contains("i0.ɵɵtextInterpolate(i0.ɵɵpipeBind1(2, 1, ctx.name))"), "{out}");
    }

    #[test]
    fn folds_pure_function_memoization_and_cascades_into_static_text() {
        let src = r#"
import * as i0 from "@angular/core";
const _c0 = (a0, a1) => ({ active: a0, count: a1 });
const _c1 = (x) => "Hi " + x;
export class PureFnComp {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: PureFnComp,
    selectors: [["app-pf"]],
    decls: 2,
    vars: 5,
    template: function PureFnComp_Template(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelementStart(0, "div");
        i0.ɵɵtext(1);
        i0.ɵɵelementEnd();
      }
      if (rf & 2) {
        i0.ɵɵproperty("config", i0.ɵɵpureFunction2(2, _c0, true, 7));
        i0.ɵɵadvance(1);
        i0.ɵɵtextInterpolate(i0.ɵɵpureFunction1(4, _c1, "Ivy"));
      }
    }
  });
}
"#;
        let (out, res) = run_adapter(src, None);
        assert!(res.compiled_sites >= 3);
        assert!(out.contains("const __ak_ng_pf_0 = /*@__PURE__*/"), "{out}");
        assert!(out.contains(r#"i0.ɵɵproperty("config", __ak_ng_pf_0)"#), "{out}");
        assert!(out.contains(r#"i0.ɵɵtext(1, "Hi Ivy")"#), "{out}");
        assert!(!out.contains("ɵɵpureFunction2"), "{out}");
        assert!(!out.contains("ɵɵpureFunction1"), "{out}");
        assert!(!out.contains("ɵɵtextInterpolate"), "{out}");
    }

    #[test]
    fn hoists_repeated_consts_and_strips_dead_debug_metadata() {
        let src = r#"
import * as i0 from "@angular/core";
export class CompA {
  static ɵcmp = i0.ɵɵdefineComponent({
    type: CompA,
    selectors: [["comp-a"]],
    decls: 2,
    vars: 0,
    consts: [[1, "card", "shadow"], [1, "card", "shadow"]],
    template: function(rf, ctx) {
      if (rf & 1) {
        i0.ɵɵelement(0, "div", 0);
        i0.ɵɵelement(1, "div", 1);
      }
    }
  });
}
(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassMetadata(CompA, [], null, null);
})();
(() => {
  (typeof ngDevMode === "undefined" || ngDevMode) && i0.ɵsetClassDebugInfo(CompA, { className: "CompA", filePath: "a.ts", lineNumber: 3 });
})();
"#;
        let (out, res) = run_adapter(src, None);
        assert!(res.compiled_sites >= 4);
        assert!(out.contains(r#"const __ak_ng_c_0 = [1,"card","shadow"];"#), "{out}");
        assert!(out.contains("consts: [__ak_ng_c_0, __ak_ng_c_0]"), "{out}");
        assert!(!out.contains("ɵsetClassMetadata"), "{out}");
        assert!(!out.contains("ɵsetClassDebugInfo"), "{out}");
    }

    #[test]
    fn static_di_specializes_root_singleton_and_erases_dead_service() {
        let src = r#"
import * as i0 from "@angular/core";
class ConfigService {
  url = "https://api.example.com";
  static ɵfac = function ConfigService_Factory(t) { return new (t || ConfigService)(); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: ConfigService, factory: ConfigService.ɵfac, providedIn: "root" });
}
class UnusedService {
  n = 1;
  static ɵfac = function UnusedService_Factory(t) { return new (t || UnusedService)(); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: UnusedService, factory: UnusedService.ɵfac, providedIn: "root" });
}
export class AppComp {
  cfg = i0.ɵɵinject(ConfigService);
  static ɵfac = function AppComp_Factory(t) { return new (t || AppComp)(); };
  static ɵcmp = i0.ɵɵdefineComponent({
    type: AppComp,
    selectors: [["app-root"]],
    decls: 0,
    vars: 0,
    template: function(rf, ctx) {}
  });
}
"#;
        let (out, res) = run_adapter(src, None);
        assert!(res.compiled_sites >= 2);
        assert!(!out.contains("UnusedService"), "{out}");
        assert!(out.contains("function __ak_ng_get_0()"), "{out}");
        assert!(out.contains("cfg = __ak_ng_get_0()"), "{out}");
        assert!(!out.contains("i0.ɵɵinject(ConfigService)"), "{out}");
    }

    #[test]
    fn bails_out_cleanly_on_overridden_service_and_impure_pure_fn() {
        let src = r#"
import * as i0 from "@angular/core";
let ext = 1;
class OverriddenService {
  static ɵfac = function(t) { return new (t || OverriddenService)(); };
  static ɵprov = i0.ɵɵdefineInjectable({ token: OverriddenService, factory: OverriddenService.ɵfac, providedIn: "root" });
}
export class AppComp {
  svc = i0.ɵɵinject(OverriddenService);
  static ɵcmp = i0.ɵɵdefineComponent({
    type: AppComp,
    selectors: [["app-root"]],
    providers: [{ provide: OverriddenService, useValue: {} }],
    decls: 1,
    vars: 2,
    template: function(rf, ctx) {
      if (rf & 1) { i0.ɵɵelement(0, "div"); }
      if (rf & 2) { i0.ɵɵproperty("x", i0.ɵɵpureFunction1(0, (a) => a + ext, 1)); }
    }
  });
}
"#;
        let (out, res) = run_adapter(src, None);
        assert!(out.contains("i0.ɵɵinject(OverriddenService)"), "{out}");
        assert!(out.contains("i0.ɵɵpureFunction1"), "{out}");
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "angular.di.fallback"),
            "{:?}",
            res.diagnostics
        );
        assert!(
            res.diagnostics
                .iter()
                .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "angular.pure_fn.fallback"),
            "{:?}",
            res.diagnostics
        );
    }
}
