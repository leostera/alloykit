//! Post-bundle **Svelte 5 Runes** (SSR + Client) AOT compiler adapter (`SvelteAdapter`) for `alloyc`.
//!
//! All Svelte 5 IR (`ir`), Oxc AST detection & soundness analysis (`analyze`), and JS codegen
//! (`codegen`) live strictly inside this crate.

pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{analyze_svelte_module, detect_svelte_bindings};
use crate::codegen::emit_svelte_plan;
use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};
use alloyc_mir::pick_safe_prefix;
use rustc_hash::FxHashSet;

/// Top-level init statement substrings belonging to bundled `svelte` internals safe to drop
/// when 100% of Svelte usages in the bundle have been statically compiled away.
const SVELTE_ERASURE_INIT_MARKERS: &[&str] = &[
    "__svelte",
    "svelte/internal",
    "disclose-version",
];

/// Declaration substrings identifying bundled `svelte/internal/server` and `svelte/internal/client`
/// helpers when SourceMap V3 provenance is unavailable.
const SVELTE_ERASURE_DECL_MARKERS: &[&str] = &[
    "ATTR_REGEX",
    "CONTENT_REGEX",
    "[&\"<]",
    "[&<]",
    "&amp;",
    "&quot;",
    "&lt;",
    "until-found",
    "svelte/internal/server",
    "svelte/internal/client",
    "create_fragment_from_html",
    "template_effect",
    "set_attribute",
    "set_text",
    "from_html",
    "attr_class",
];

/// Post-bundle Svelte 5 Runes AOT adapter implementing `alloyc_adapter::BundleAdapter`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SvelteAdapter;

impl BundleAdapter for SvelteAdapter {
    fn name(&self) -> &'static str {
        "svelte"
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bindings = detect_svelte_bindings(ctx);
        if bindings.is_empty() {
            return AdapterResult::default();
        }

        let safe_prefix = pick_safe_prefix(ctx.source, "__ak_sv");
        let plan = analyze_svelte_module(ctx, &bindings, &safe_prefix);
        let emitted = emit_svelte_plan(&plan);

        if emitted.compiled_sites == 0 && emitted.edits.is_empty() {
            return AdapterResult {
                diagnostics: emitted.diagnostics,
                ..AdapterResult::default()
            };
        }

        let mut erased_packages = FxHashSet::default();
        if plan.can_erase_svelte {
            erased_packages.insert("svelte".to_string());
        }

        AdapterResult {
            edits: emitted.edits,
            compiled_sites: emitted.compiled_sites,
            erased_packages,
            erasure_init_markers: if plan.can_erase_svelte {
                SVELTE_ERASURE_INIT_MARKERS.to_vec()
            } else {
                Vec::new()
            },
            erasure_decl_markers: if plan.can_erase_svelte {
                SVELTE_ERASURE_DECL_MARKERS.to_vec()
            } else {
                Vec::new()
            },
            diagnostics: emitted.diagnostics,
        }
    }
}
