pub mod allocation;
pub mod compat;
pub mod dispatch;
pub mod osr;

use alloyc_air::{JsonResponseSpec, StringDispatchTable, TargetProfile, APPLE_WEBKIT_JSC};
use alloyc_codegen_js::TargetCodegen;

pub use allocation::{
    emit_array_collect, emit_array_hole_check, emit_fixed_shape_object, emit_object_entries_loop,
    fits_inline_storage, ArrayCollectLength, ArrayCollectSpec, ArrayHoleCheckSpec,
    ObjectEntriesLoopSpec, ObjectFieldSpec, JSC_CONTIGUOUS_ARRAY_LIMIT,
    JSC_INLINE_PROPERTY_CAPACITY,
};
pub use compat::{
    emit_buffer_reclaim, emit_json_response, emit_url_can_parse, BufferReclaimSpec, WebKitCompat,
};
pub use dispatch::{
    emit_split_string_dispatch, JscTuning, SplitStringDispatch, DEFAULT_MAP_DISPATCH_THRESHOLD,
    DEFAULT_STRING_SWITCH_MIN_ARMS,
};
pub use osr::{
    emit_int32_coercion, emit_int32_guarded_switch, emit_property_clear, emit_try_catch_helper,
    Int32GuardedSwitchSpec, PropertyClearSpec, TryCatchHelperSpec,
};

/// Apple WebKit / JavaScriptCore (`apple-webkit-jsc`) target lowering backend.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JscTarget {
    pub compat: WebKitCompat,
    pub tuning: JscTuning,
}

impl JscTarget {
    /// Default `apple-webkit-jsc` target (broad Safari 15.4+ WebKit compatibility).
    pub const fn new() -> Self {
        Self {
            compat: WebKitCompat::Safari15Plus,
            tuning: JscTuning {
                string_switch_min_arms: DEFAULT_STRING_SWITCH_MIN_ARMS,
                map_dispatch_threshold: DEFAULT_MAP_DISPATCH_THRESHOLD,
                contiguous_array_limit: JSC_CONTIGUOUS_ARRAY_LIMIT,
                inline_bytecode_budget: 700,
            },
        }
    }

    /// Modern Safari 17.4+ / WebKit target enabling native `Response.json`,
    /// ungated `ArrayBuffer.prototype.transfer`, and direct `URL.canParse`.
    pub const fn safari_17_4() -> Self {
        Self {
            compat: WebKitCompat::Safari17_4Plus,
            tuning: JscTuning {
                string_switch_min_arms: DEFAULT_STRING_SWITCH_MIN_ARMS,
                map_dispatch_threshold: DEFAULT_MAP_DISPATCH_THRESHOLD,
                contiguous_array_limit: JSC_CONTIGUOUS_ARRAY_LIMIT,
                inline_bytecode_budget: 700,
            },
        }
    }

    /// Construct a JSC target with explicit WebKit compatibility floor and tuning parameters.
    pub const fn with_config(compat: WebKitCompat, tuning: JscTuning) -> Self {
        Self { compat, tuning }
    }

    /// Emit a split string dispatch so callers can hoist the `Map` declaration outside hot functions.
    pub fn emit_split_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> SplitStringDispatch {
        emit_split_string_dispatch(table, table_var, self.tuning)
    }

    /// Emit a Butterfly-friendly fixed-length array collection loop.
    pub fn emit_array_collect(&self, spec: &ArrayCollectSpec<'_>) -> String {
        emit_array_collect(spec, self.tuning.contiguous_array_limit)
    }

    /// Emit an `ArrayBuffer.prototype.transfer(0)` reclamation statement gated by `self.compat`.
    pub fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec<'_>) -> String {
        emit_buffer_reclaim(spec, self.compat)
    }

    /// Emit a URL validity check expression safe for `self.compat`.
    pub fn emit_url_can_parse(&self, url_js: &str) -> String {
        emit_url_can_parse(url_js, self.compat)
    }

    /// Pre-await variable drops are a no-op on JSC (`pre_await_drop == false`).
    pub const fn emit_pre_await_drop(&self, _var_js: &str) -> &'static str {
        ""
    }
}

impl TargetCodegen for JscTarget {
    fn profile(&self) -> TargetProfile {
        TargetProfile {
            triple: APPLE_WEBKIT_JSC.triple,
            engine: APPLE_WEBKIT_JSC.engine,
            string_dispatch_mode: APPLE_WEBKIT_JSC.string_dispatch_mode,
            string_dispatch_threshold: self.tuning.map_dispatch_threshold,
            auto_free_min_bytes: APPLE_WEBKIT_JSC.auto_free_min_bytes,
            pre_await_drop: APPLE_WEBKIT_JSC.pre_await_drop,
            use_fast_json_response: self.compat.supports_response_json(),
        }
    }

    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        emit_json_response(spec, self.compat)
    }

    fn emit_string_dispatch(&self, table: &StringDispatchTable, table_var: &str) -> String {
        self.emit_split_string_dispatch(table, table_var)
            .into_inline_statement()
    }
}
