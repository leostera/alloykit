use crate::V8Target;

/// Specification for Perceus/FBIP-style deterministic `ArrayBuffer` reclamation via
/// ES2024 `ArrayBuffer.prototype.transfer(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFreeBufferSpec {
    /// JS expression evaluating to the owned `ArrayBuffer` (e.g. `buf` or `u8.buffer`).
    pub buffer_expr: String,
    /// Statically known byte length, if constant-folded. When `Some(n)` with
    /// `n < auto_free_min_bytes`, no reclamation wrapper is emitted.
    pub known_byte_length: Option<usize>,
    /// Statements forming the live region where `buffer_expr` is read/written.
    pub region_body_js: String,
}

/// Specification for Pre-Await Non-Lexical Lifetime (NLL) local drop.
///
/// Clears dead uncaptured local bindings (`x = undefined;`) immediately before an
/// `await` expression so V8's `JSAsyncFunctionObject` does not retain large payloads
/// across suspension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreAwaitDropSpec {
    /// Local `let` bindings proven dead and uncaptured across the following `await`.
    pub binding_names: Vec<String>,
    /// The `await` statement executed after dropping the dead bindings.
    pub await_stmt_js: String,
}

impl V8Target {
    /// Emit deterministic `ArrayBuffer.prototype.transfer(0)` cleanup wrapped in `try/finally`,
    /// tuned to V8's external-memory page threshold (`auto_free_min_bytes`, default 4096B).
    pub fn emit_auto_free_buffer(&self, spec: &AutoFreeBufferSpec) -> String {
        let min_bytes = self.tuning.auto_free_min_bytes;
        if let Some(known) = spec.known_byte_length
            && known < min_bytes
        {
            return spec.region_body_js.clone();
        }

        let ab = &spec.buffer_expr;
        let mut cond = format!("!{ab}.detached");
        if spec.known_byte_length.is_none() && min_bytes > 0 {
            cond.push_str(&format!("&&{ab}.byteLength>={min_bytes}"));
        }
        if !self.tuning.omit_transfer_feature_check {
            cond.push_str(&format!("&&typeof {ab}.transfer===\"function\""));
        }

        format!(
            "try{{{body}}}finally{{if({cond}){ab}.transfer(0);}}",
            body = spec.region_body_js
        )
    }

    /// Emit `x=undefined;` drops before `await` when `pre_await_drop` is enabled for V8.
    pub fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> String {
        if !self.tuning.pre_await_drop || spec.binding_names.is_empty() {
            return spec.await_stmt_js.clone();
        }
        let mut out = String::new();
        for name in &spec.binding_names {
            out.push_str(&format!("{name}=undefined;"));
        }
        out.push_str(&spec.await_stmt_js);
        out
    }
}
