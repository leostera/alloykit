pub mod analyze;
pub mod codegen;
pub mod ir;

use crate::analyze::{
    analyze_xstate_module, compute_normalize_xstate_cjs_edits, detect_xstate_bindings,
};
use crate::codegen::{emit_flat_fsm, emit_inline_xstate_runtime, XStateRuntimeRefs};
use crate::ir::lower_machine_to_flat_fsm;
use alloyc_adapter::{
    AdapterContext, AdapterResult, BundleAdapter, Diagnostic, DiscoveredSymbol, ExportOrigin,
};
use alloyc_mir::{pick_safe_prefix, TextEdit};
use rustc_hash::FxHashSet;

#[derive(Debug, Default, Clone, Copy)]
pub struct XStateAdapter;

impl BundleAdapter for XStateAdapter {
    fn name(&self) -> &'static str {
        "xstate"
    }

    fn discover_exports(&self, ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        let detected = detect_xstate_bindings(ctx);
        let mut out = Vec::new();
        for (orig, locals) in detected.by_original {
            for local in locals {
                out.push(DiscoveredSymbol {
                    local_name: local,
                    origin: ExportOrigin {
                        package: "xstate".to_string(),
                        original_name: Some(orig.clone()),
                        source_path: None,
                        is_namespace: false,
                    },
                });
            }
        }
        for ns in detected.namespaces {
            out.push(DiscoveredSymbol {
                local_name: ns,
                origin: ExportOrigin {
                    package: "xstate".to_string(),
                    original_name: None,
                    source_path: None,
                    is_namespace: true,
                },
            });
        }
        out
    }

    fn pre_normalize(&self, ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        let bindings = detect_xstate_bindings(ctx);
        if bindings.namespaces.is_empty() {
            return Vec::new();
        }
        compute_normalize_xstate_cjs_edits(ctx, &bindings.namespaces)
    }

    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
        let bindings = detect_xstate_bindings(ctx);
        if bindings.is_empty() {
            return AdapterResult::default();
        }

        let analyzed = analyze_xstate_module(ctx, &bindings);
        let mut diagnostics = Vec::new();
        let mut rejected_count = analyzed.rejected.len();

        for rej in &analyzed.rejected {
            diagnostics.push(Diagnostic::fallback(
                "xstate",
                "xstate.machine.fallback",
                format!("{} ({})", rej.reason, rej.site),
                rej.span,
            ));
        }

        let mut lowered = Vec::new();
        let mut lowered_ids = FxHashSet::default();

        for m in analyzed.machines {
            match lower_machine_to_flat_fsm(&m.ir) {
                Ok(fsm) => {
                    lowered_ids.insert(m.id);
                    lowered.push((m, fsm));
                }
                Err(err) => {
                    rejected_count += 1;
                    let site = m
                        .var_name
                        .as_ref()
                        .map(|n| format!("machine:{n}"))
                        .unwrap_or_else(|| format!("machine#{}", m.id));
                    diagnostics.push(Diagnostic::fallback(
                        "xstate",
                        "xstate.lower.fallback",
                        format!("{} ({site})", err.message),
                        Some((m.call_span.start as usize, m.call_span.end as usize)),
                    ));
                }
            }
        }

        if lowered.is_empty() {
            return AdapterResult {
                diagnostics,
                ..AdapterResult::default()
            };
        }

        let prefix = pick_safe_prefix(ctx.source, "__ak_px");
        let rt = XStateRuntimeRefs::with_prefix(&prefix);
        let mut edits = Vec::new();

        for (machine, fsm) in &lowered {
            let emitted = emit_flat_fsm(fsm, &format!("{prefix}_m{}", machine.id), &rt);
            let replacement = format!(
                "(() => {{\n{}\nreturn {};\n}})()",
                emitted.helper_decls, emitted.machine_expr
            );
            edits.push(TextEdit::new(
                machine.call_span.start as usize,
                machine.call_span.end as usize,
                replacement,
            ));
            let label = machine.var_name.as_deref().unwrap_or(fsm.id.as_str());
            diagnostics.push(Diagnostic::compiled(
                "xstate",
                "xstate.machine.compiled",
                format!(
                    "Compiled XState machine \"{label}\" ({} flat states)",
                    fsm.states.len()
                ),
                Some((
                    machine.call_span.start as usize,
                    machine.call_span.end as usize,
                )),
            ));
        }

        let mut compiled_actors = 0usize;
        for ac in &analyzed.actor_calls {
            if !lowered_ids.contains(&ac.machine_id) {
                continue;
            }
            edits.push(TextEdit::new(
                ac.callee_span.start as usize,
                ac.callee_span.end as usize,
                rt.create_actor.clone(),
            ));
            compiled_actors += 1;
        }

        // Replace dead non-exported `setup(...)` initializers with `void 0` so no xstate ref lingers.
        for sp in &analyzed.dead_setup_init_spans {
            edits.push(TextEdit::new(
                sp.start as usize,
                sp.end as usize,
                "void 0".to_string(),
            ));
        }

        let runtime_prelude = format!(
            "{}\n",
            emit_inline_xstate_runtime(&rt, compiled_actors > 0)
        );
        edits.push(TextEdit::new(0, 0, runtime_prelude));

        let mut erased_packages = FxHashSet::default();
        if rejected_count == 0 {
            erased_packages.insert("xstate".to_string());
        }

        AdapterResult {
            edits,
            compiled_sites: lowered.len() + compiled_actors,
            erased_packages,
            erasure_init_markers: vec!["xstate.init", "xstate.stop", "xstate.assign"],
            erasure_decl_markers: vec![
                "xstate.init",
                "xstate.stop",
                "xstate.error",
                "xstate.assign",
                "xstate.raise",
                "xstate.log",
                "xstate.promise",
                "StateMachine",
                "StateNode",
                "__xstatenode",
                "__xstate__",
                "xstate$$type",
                "@@observable",
                "findLeastCommonAncestor",
                "createStateConfig",
            ],
            diagnostics,
        }
    }
}
