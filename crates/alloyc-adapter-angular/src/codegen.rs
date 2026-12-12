//! Pure JS emitter for `alloyc-adapter-angular`.
//! Lowers `AngularModuleIr` into non-overlapping `TextEdit`s and clean module prelude helpers.

use crate::ir::{
    escape_js_string, AngularModuleIr, ByteSpan, CreationTextFoldIr, FoldedPureFnIr,
    HoistedConstArrayIr, StaticServiceOptIr, UpdateBlockOptIr, UpdateBlockStyle, UpdateItemIr,
};
use alloyc_adapter::Diagnostic;
use alloyc_mir::{apply_text_edits, TextEdit};

/// Output of lowering an `AngularModuleIr` into source edits and diagnostics.
#[derive(Debug, Default)]
pub struct EmittedAngularEdits {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    pub diagnostics: Vec<Diagnostic>,
}

/// Emit module-level hoisted `consts` array declaration.
pub fn emit_hoisted_const_decl(entry: &HoistedConstArrayIr) -> String {
    format!("const {} = {};", entry.var_name, entry.literal_js)
}

/// Emit module-level hoisted pure-function evaluation declaration.
pub fn emit_hoisted_pure_fn_decl(pf: &FoldedPureFnIr) -> String {
    format!(
        "const {} = /*@__PURE__*/ ({})({});",
        pf.var_name,
        pf.fn_src,
        pf.arg_srcs.join(", ")
    )
}

/// Emit O(1) lazy singleton getter for a closed-world `providedIn: "root"` pure service.
pub fn emit_singleton_getter(cache_var: &str, getter_name: &str, class_name: &str) -> String {
    format!(
        "var {cache_var};\nfunction {getter_name}() {{ return {cache_var} || ({cache_var} = new {class_name}()); }}"
    )
}

/// Emit creation-mode `ɵɵtext(slotIdx, "folded")` call preserving exact slot index.
pub fn emit_folded_text_call(tf: &CreationTextFoldIr) -> String {
    format!(
        "{}({}, {})",
        tf.callee_src,
        tf.slot_index,
        escape_js_string(&tf.folded_value)
    )
}

/// Emit an `UpdateItemIr` expression/statement, applying any nested edits contained within it.
fn emit_update_item(
    source: &str,
    item: &UpdateItemIr,
    nested_edits: &[TextEdit],
    as_statement: bool,
) -> String {
    match item {
        UpdateItemIr::StaticAdvance {
            callee_src, delta, ..
        } => {
            if as_statement {
                format!("{callee_src}({delta});")
            } else {
                format!("{callee_src}({delta})")
            }
        }
        UpdateItemIr::SimplifiedProperty {
            property_callee_src,
            prop_name,
            folded_value,
            ..
        } => {
            let call = format!(
                "{property_callee_src}({}, {})",
                escape_js_string(prop_name),
                escape_js_string(folded_value)
            );
            if as_statement {
                format!("{call};")
            } else {
                call
            }
        }
        UpdateItemIr::Preserved { span, is_expr } => {
            let raw = &source[span.start..span.end];
            let local_edits: Vec<TextEdit> = nested_edits
                .iter()
                .filter(|e| e.start >= span.start && e.end <= span.end)
                .map(|e| {
                    TextEdit::new(
                        e.start - span.start,
                        e.end - span.start,
                        e.replacement.clone(),
                    )
                })
                .collect();
            let rendered = if local_edits.is_empty() {
                raw.to_string()
            } else {
                apply_text_edits(raw, &local_edits)
            };
            if as_statement && *is_expr && !rendered.trim_end().ends_with(';') {
                format!("{rendered};")
            } else {
                rendered
            }
        }
    }
}

/// Emit replacement JS for an optimized `rf & 2` update block.
pub fn emit_update_block(
    source: &str,
    ub: &UpdateBlockOptIr,
    nested_edits: &[TextEdit],
) -> String {
    if ub.items.is_empty() {
        return match ub.style {
            UpdateBlockStyle::IfStatement | UpdateBlockStyle::LogicalAndStmt => String::new(),
            UpdateBlockStyle::LogicalAndSeqExpr => "void 0".to_string(),
        };
    }

    match ub.style {
        UpdateBlockStyle::IfStatement => {
            let body: Vec<String> = ub
                .items
                .iter()
                .map(|item| emit_update_item(source, item, nested_edits, true))
                .collect();
            format!("if ({}) {{\n{}\n}}", ub.guard_test_src, body.join("\n"))
        }
        UpdateBlockStyle::LogicalAndStmt => {
            let parts: Vec<String> = ub
                .items
                .iter()
                .map(|item| emit_update_item(source, item, nested_edits, false))
                .collect();
            if parts.len() == 1 {
                format!("{} && {};", ub.guard_test_src, parts[0])
            } else {
                format!("{} && ({});", ub.guard_test_src, parts.join(", "))
            }
        }
        UpdateBlockStyle::LogicalAndSeqExpr => {
            let parts: Vec<String> = ub
                .items
                .iter()
                .map(|item| emit_update_item(source, item, nested_edits, false))
                .collect();
            if parts.len() == 1 {
                format!("{} && {}", ub.guard_test_src, parts[0])
            } else {
                format!("{} && ({})", ub.guard_test_src, parts.join(", "))
            }
        }
    }
}

/// Lower a complete `AngularModuleIr` into non-overlapping `TextEdit`s and structured `Diagnostic`s.
pub fn lower_angular_module(source: &str, ir: &AngularModuleIr) -> EmittedAngularEdits {
    let mut out = EmittedAngularEdits::default();

    // Forward all analyzer fallback diagnostics.
    for fb in &ir.fallbacks {
        out.diagnostics.push(Diagnostic::fallback(
            "angular",
            fb.code(),
            fb.to_string(),
            fb.span().map(ByteSpan::as_tuple),
        ));
    }

    // 1. Collect deletion / replacement outer spans (dead metadata + dead services) so any
    //    inner edits inside deleted regions are dropped cleanly without emitting dead prelude vars.
    let mut deleted_outer_spans: Vec<ByteSpan> = Vec::new();
    for dm in &ir.dead_metadata {
        deleted_outer_spans.push(dm.span);
    }
    for svc in &ir.static_services {
        if let StaticServiceOptIr::DeadService { delete_spans, .. } = svc {
            deleted_outer_spans.extend(delete_spans.iter().copied());
        }
    }
    let is_in_deleted = |sp: ByteSpan| deleted_outer_spans.iter().any(|d| d.contains(sp));

    // Also collect spans of rewritten update blocks so inner pure-fn / DI edits inside a
    // rewritten update block are applied *inside* `emit_update_block` instead of colliding.
    let active_update_blocks: Vec<&UpdateBlockOptIr> = ir
        .update_blocks
        .iter()
        .filter(|ub| !is_in_deleted(ub.guard_span))
        .collect();
    let is_in_update_block = |sp: ByteSpan| {
        active_update_blocks
            .iter()
            .any(|ub| ub.guard_span.contains(sp))
    };

    // Track which inner spans are actually referenced inside preserved items of active update blocks
    // (so pure-fns inside *deleted* `ɵɵtextInterpolate*` calls are NOT hoisted into dead vars!).
    let is_in_preserved_update_item = |sp: ByteSpan| {
        active_update_blocks.iter().any(|ub| {
            ub.items.iter().any(|item| match item {
                UpdateItemIr::Preserved { span, .. } => span.contains(sp),
                _ => false,
            })
        })
    };

    let mut prelude_decls: Vec<String> = Vec::new();
    let mut nested_update_edits: Vec<TextEdit> = Vec::new();

    // 2. Dead metadata & ngDevMode guards.
    for dm in &ir.dead_metadata {
        out.edits.push(TextEdit::new(
            dm.span.start,
            dm.span.end,
            dm.replacement.clone(),
        ));
        out.compiled_sites += 1;
        let (code, label) = match dm.kind {
            crate::ir::DeadMetadataKind::ClassDebugInfo => {
                ("angular.metadata.stripped", "Stripped ɵsetClassDebugInfo")
            }
            crate::ir::DeadMetadataKind::ClassMetadata => {
                ("angular.metadata.stripped", "Stripped ɵsetClassMetadata")
            }
            crate::ir::DeadMetadataKind::NgDevModeGuard => {
                ("angular.dev_mode.stripped", "Stripped ngDevMode guard")
            }
        };
        out.diagnostics.push(Diagnostic::compiled(
            "angular",
            code,
            label,
            Some(dm.span.as_tuple()),
        ));
    }

    // 3. Static DI optimizations (dead service erasure & singleton fast path).
    for svc in &ir.static_services {
        match svc {
            StaticServiceOptIr::DeadService {
                class_name,
                span,
                delete_spans,
            } => {
                for sp in delete_spans {
                    // Avoid double-deleting spans already covered by dead_metadata.
                    if !ir.dead_metadata.iter().any(|dm| dm.span.contains(*sp)) {
                        out.edits.push(TextEdit::delete(sp.start, sp.end));
                    }
                }
                out.compiled_sites += 1;
                out.diagnostics.push(Diagnostic::compiled(
                    "angular",
                    "angular.di.dead_service_erased",
                    format!("Erased unreferenced root service `{class_name}`"),
                    Some(span.as_tuple()),
                ));
            }
            StaticServiceOptIr::SingletonFastPath {
                class_name,
                span,
                cache_var,
                getter_name,
                inject_call_spans,
            } => {
                let mut used = 0usize;
                let call_js = format!("{getter_name}()");
                for &sp in inject_call_spans {
                    if is_in_deleted(sp) {
                        continue;
                    }
                    if is_in_update_block(sp) {
                        if is_in_preserved_update_item(sp) {
                            nested_update_edits.push(TextEdit::new(
                                sp.start,
                                sp.end,
                                call_js.clone(),
                            ));
                            used += 1;
                        }
                    } else {
                        out.edits.push(TextEdit::new(sp.start, sp.end, call_js.clone()));
                        used += 1;
                    }
                }
                if used > 0 {
                    // Emit right after the service class declaration so `new ClassName()`
                    // never triggers forward-TDZ wrappers in downstream minifiers; the
                    // `function` declaration is still hoisted across the entire module.
                    out.edits.push(TextEdit::insert(
                        span.end,
                        format!(
                            "\n{}\n",
                            emit_singleton_getter(cache_var, getter_name, class_name)
                        ),
                    ));
                    out.compiled_sites += used;
                    out.diagnostics.push(Diagnostic::compiled(
                        "angular",
                        "angular.di.singleton_fast_path",
                        format!(
                            "Specialized root service `{class_name}` ({used} direct singleton injection(s))"
                        ),
                        Some(span.as_tuple()),
                    ));
                }
            }
        }
    }

    // 4. Hoisted repeated `consts` arrays.
    for hc in &ir.hoisted_consts {
        let live_targets: Vec<ByteSpan> = hc
            .target_spans
            .iter()
            .copied()
            .filter(|sp| !is_in_deleted(*sp) && !is_in_update_block(*sp))
            .collect();
        if live_targets.len() < 2 {
            continue;
        }
        prelude_decls.push(emit_hoisted_const_decl(hc));
        for sp in &live_targets {
            out.edits
                .push(TextEdit::new(sp.start, sp.end, hc.var_name.clone()));
        }
        out.compiled_sites += live_targets.len();
        out.diagnostics.push(Diagnostic::compiled(
            "angular",
            "angular.consts.hoisted",
            format!(
                "Hoisted repeated Ivy consts array `{}` ({} occurrences)",
                hc.var_name,
                live_targets.len()
            ),
            live_targets.first().map(|s| s.as_tuple()),
        ));
    }

    // 5. Folded `ɵɵpureFunction0..8` calls (skipping any strictly nested inside another folded pureFn).
    for (idx, pf) in ir.folded_pure_fns.iter().enumerate() {
        if is_in_deleted(pf.call_span) {
            continue;
        }
        let nested_in_outer_pf = ir
            .folded_pure_fns
            .iter()
            .enumerate()
            .any(|(j, other)| j != idx && other.call_span.contains(pf.call_span));
        if nested_in_outer_pf {
            continue;
        }
        let in_ub = is_in_update_block(pf.call_span);
        if in_ub && !is_in_preserved_update_item(pf.call_span) {
            // This pureFunction was inside a `ɵɵtextInterpolate*` that was folded to creation mode!
            continue;
        }
        let replacement = if let Some(lit) = pf
            .folded_prim
            .as_ref()
            .and_then(crate::ir::IvyConstPrim::to_js_literal)
        {
            lit
        } else {
            prelude_decls.push(emit_hoisted_pure_fn_decl(pf));
            pf.var_name.clone()
        };

        if in_ub {
            nested_update_edits.push(TextEdit::new(
                pf.call_span.start,
                pf.call_span.end,
                replacement,
            ));
        } else {
            out.edits.push(TextEdit::new(
                pf.call_span.start,
                pf.call_span.end,
                replacement,
            ));
        }
        out.compiled_sites += 1;
        out.diagnostics.push(Diagnostic::compiled(
            "angular",
            "angular.pure_fn.folded",
            format!("Folded ɵɵpureFunction{} into constant", pf.arity),
            Some(pf.call_span.as_tuple()),
        ));
    }

    // 6. Creation-mode `ɵɵtext(slotIdx, "folded")` rewrites (slot index strictly preserved!).
    for tf in &ir.text_folds {
        if is_in_deleted(tf.call_span) {
            continue;
        }
        out.edits.push(TextEdit::new(
            tf.call_span.start,
            tf.call_span.end,
            emit_folded_text_call(tf),
        ));
        out.compiled_sites += 1;
        out.diagnostics.push(Diagnostic::compiled(
            "angular",
            "angular.template.text_folded",
            format!(
                "Folded static interpolation into creation-mode ɵɵtext(slot {})",
                tf.slot_index
            ),
            Some(tf.call_span.as_tuple()),
        ));
    }

    // 7. Update-mode (`rf & 2`) optimizations (interpolation removal, advance coalescing,
    //    property simplification, and empty update block elimination).
    for ub in active_update_blocks {
        let replacement = emit_update_block(source, ub, &nested_update_edits);
        out.edits.push(TextEdit::new(
            ub.guard_span.start,
            ub.guard_span.end,
            replacement,
        ));
        let ops = ub.folded_interpolations + ub.coalesced_advances + ub.simplified_properties;
        out.compiled_sites += ops.max(1);
        let msg = if ub.items.is_empty() {
            format!(
                "Eliminated dead update block in `{}` ({} folded interpolation(s), {} advance(s) removed)",
                ub.component_name, ub.folded_interpolations, ub.coalesced_advances
            )
        } else {
            format!(
                "Optimized update block in `{}` ({} folded interpolation(s), {} coalesced advance(s), {} simplified property(s))",
                ub.component_name,
                ub.folded_interpolations,
                ub.coalesced_advances,
                ub.simplified_properties
            )
        };
        out.diagnostics.push(Diagnostic::compiled(
            "angular",
            if ub.items.is_empty() {
                "angular.template.dead_update_eliminated"
            } else {
                "angular.template.update_optimized"
            },
            msg,
            Some(ub.guard_span.as_tuple()),
        ));
    }

    // 8. Emit hoisted prelude declarations right after top-level imports (zero TDZ).
    if !prelude_decls.is_empty() {
        let sep = if ir.prelude_insert_offset > 0 {
            "\n"
        } else {
            ""
        };
        out.edits.push(TextEdit::insert(
            ir.prelude_insert_offset,
            format!("{sep}{}\n", prelude_decls.join("\n")),
        ));
    }

    out
}
