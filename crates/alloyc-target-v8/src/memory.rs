use crate::V8Target;
use alloyc_air::{BufferKind, BufferReclaimSpec};
use alloyc_codegen_js::TargetCodegen;

/// Specification for wrapping a live region in Perceus/FBIP deterministic `ArrayBuffer`
/// reclamation (`try { ... } finally { ... }`) via `TargetCodegen::emit_buffer_reclaim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFreeBufferSpec {
    /// Local binding holding the owned `ArrayBuffer` (or `TypedArray` when `kind` is set).
    pub buffer_expr: String,
    /// Statically known byte length, if constant-folded. When `Some(n)` with
    /// `n < auto_free_min_bytes`, no reclamation wrapper is emitted.
    pub known_byte_length: Option<usize>,
    /// Statements forming the live region where `buffer_expr` is read/written.
    pub region_body_js: String,
}

impl V8Target {
    /// Emit a `try/finally` region that deterministically frees `spec.buffer_expr` via
    /// `TargetCodegen::emit_buffer_reclaim`, tuned to V8's external-memory page threshold
    /// (`auto_free_min_bytes`, default 4096B).
    pub fn emit_auto_free_buffer(&self, spec: &AutoFreeBufferSpec) -> String {
        let reclaim = self.emit_buffer_reclaim(&BufferReclaimSpec {
            binding_js: spec.buffer_expr.clone(),
            kind: BufferKind::ArrayBuffer,
            static_byte_length: spec.known_byte_length,
            size_var_js: None,
        });
        match reclaim {
            Some(cleanup) => format!("try{{{body}}}finally{{{cleanup}}}", body = spec.region_body_js),
            None => spec.region_body_js.clone(),
        }
    }
}
