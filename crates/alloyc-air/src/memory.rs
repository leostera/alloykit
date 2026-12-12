use serde::{Deserialize, Serialize};

/// Whether a reclaimable buffer binding is a direct `ArrayBuffer` or a `TypedArray` view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferKind {
    ArrayBuffer,
    TypedArray,
}

/// Framework-agnostic specification for deterministic region-based `ArrayBuffer.prototype.transfer(0)`
/// reclamation (verified by `specs/ts_buffer_reclaim.spock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferReclaimSpec {
    /// Local binding name holding the `ArrayBuffer` or `TypedArray` (e.g. `buf`).
    pub binding_js: String,
    /// Whether `binding_js` is an `ArrayBuffer` directly or a `TypedArray` whose `.buffer` is freed.
    pub kind: BufferKind,
    /// Known static allocation byte size, if statically provable.
    /// When `Some(n)` with `n < profile.auto_free_min_bytes`, reclamation is skipped to avoid
    /// lazy `.buffer` materialization overhead on small views.
    pub static_byte_length: Option<usize>,
    /// Optional hoisted temporary binding holding the constructor's first argument.
    /// When `Some(sz)`, emits `typeof sz === "number" &&` so borrowed caller `ArrayBuffer`s
    /// passed to `new Uint8Array(arg)` are never detached.
    pub size_var_js: Option<String>,
}

/// Framework-agnostic specification for pre-`await` non-lexical lifetime (NLL) local drops
/// (`x = undefined;`) freeing dead heap payloads before async suspension
/// (verified by `specs/ts_pre_await_drop.spock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreAwaitDropSpec {
    /// Dead, uncaptured, non-reassigned local bindings to clear before `await`.
    pub bindings_js: Vec<String>,
}
