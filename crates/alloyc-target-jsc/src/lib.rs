pub mod allocation;
pub mod compat;
pub mod dispatch;
pub mod osr;

use alloyc_air::{
    ArrayHoleCheckSpec, BufferReclaimSpec, JsonResponseSpec, ObjectEntriesLoopSpec,
    PreAwaitDropSpec, StreamTransformSpec, StringDispatchTable, TargetProfile, UrlParseCheckSpec,
    UrlPathnameSpec, WebCryptoDigestSpec, APPLE_WEBKIT_JSC,
};
use alloyc_codegen_js::{
    emit_array_hole_check_for_profile, emit_buffer_reclaim_for_profile,
    emit_object_entries_loop_for_profile, emit_pre_await_drop_for_profile,
    emit_stream_transform_for_profile, emit_url_pathname_for_profile,
    emit_web_crypto_digest_for_profile, EmittedDispatch, TargetCodegen,
};

pub use allocation::{
    emit_array_collect, emit_fixed_shape_object, fits_inline_storage, ArrayCollectLength,
    ArrayCollectSpec, ObjectFieldSpec, JSC_CONTIGUOUS_ARRAY_LIMIT, JSC_INLINE_PROPERTY_CAPACITY,
};
pub use compat::{emit_json_response, emit_url_can_parse, WebKitCompat};
pub use dispatch::{
    emit_hoisted_string_dispatch, JscTuning, DEFAULT_MAP_DISPATCH_THRESHOLD,
    DEFAULT_STRING_SWITCH_MIN_ARMS,
};
pub use osr::{
    emit_int32_coercion, emit_int32_guarded_switch, emit_property_clear, emit_try_catch_helper,
    Int32GuardedSwitchSpec, PropertyClearSpec, TryCatchHelperSpec,
};

/// Apple WebKit / JavaScriptCore (`apple-webkit-jsc`) target lowering backend.
///
/// Implements the unified `TargetCodegen` contract with JSC-specific lowerings:
/// - 3-tier string dispatch (`if/else if` -> `op_switch_string` -> hoisted `Map` +
///   `!== undefined`-narrowed `SpecInt32Only` dense integer `switch`)
/// - WebKit/Safari compatibility tiers (`Safari15Plus` feature guards vs `Safari17_4Plus`
///   native `Response.json`, ungated `ArrayBuffer.prototype.transfer`, and `URL.canParse`)
/// - JSC Butterfly/Structure primitives (inline-slot fixed-shape literals, pre-sized
///   `new Array(n)` collects, `(i in arr)` hole checks, `for-in` entries loops, no `delete`)
/// - No-op pre-`await` local drops (`pre_await_drop == false`)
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
                inline_bytecode_budget: APPLE_WEBKIT_JSC.inline_bytecode_budget,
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
                inline_bytecode_budget: APPLE_WEBKIT_JSC.inline_bytecode_budget,
            },
        }
    }

    /// Construct a JSC target with explicit WebKit compatibility floor and tuning parameters.
    pub const fn with_config(compat: WebKitCompat, tuning: JscTuning) -> Self {
        Self { compat, tuning }
    }

    /// Emit a Butterfly-friendly fixed-length array collection loop capped at `contiguous_array_limit`.
    pub fn emit_array_collect(&self, spec: &ArrayCollectSpec<'_>) -> String {
        emit_array_collect(spec, self.tuning.contiguous_array_limit)
    }
}

impl TargetCodegen for JscTarget {
    fn profile(&self) -> TargetProfile {
        let mut profile = APPLE_WEBKIT_JSC;
        profile.string_dispatch_threshold = self.tuning.map_dispatch_threshold;
        profile.inline_bytecode_budget = self.tuning.inline_bytecode_budget;
        profile.use_fast_json_response = self.compat.supports_response_json();
        profile.omit_transfer_feature_check = self.compat.supports_array_buffer_transfer();
        profile
    }

    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        emit_json_response(spec, self.compat)
    }

    fn emit_hoisted_string_dispatch(
        &self,
        table: &StringDispatchTable,
        table_var: &str,
    ) -> EmittedDispatch {
        emit_hoisted_string_dispatch(table, table_var, self.tuning)
    }

    fn emit_buffer_reclaim(&self, spec: &BufferReclaimSpec) -> Option<String> {
        emit_buffer_reclaim_for_profile(spec, &self.profile())
    }

    fn emit_pre_await_drop(&self, spec: &PreAwaitDropSpec) -> Option<String> {
        emit_pre_await_drop_for_profile(spec, &self.profile())
    }

    fn emit_url_can_parse(&self, spec: &UrlParseCheckSpec) -> String {
        emit_url_can_parse(spec, self.compat)
    }

    fn emit_url_pathname(&self, spec: &UrlPathnameSpec) -> String {
        emit_url_pathname_for_profile(spec, &self.profile())
    }

    fn emit_web_crypto_digest(&self, spec: &WebCryptoDigestSpec) -> String {
        emit_web_crypto_digest_for_profile(spec)
    }

    fn emit_web_crypto_uuid(&self) -> String {
        "crypto.randomUUID()".to_string()
    }

    fn emit_stream_transform(&self, spec: &StreamTransformSpec) -> String {
        emit_stream_transform_for_profile(spec)
    }

    fn emit_array_hole_check(&self, spec: &ArrayHoleCheckSpec) -> String {
        emit_array_hole_check_for_profile(spec, &self.profile())
    }

    fn emit_object_entries_loop(&self, spec: &ObjectEntriesLoopSpec) -> String {
        emit_object_entries_loop_for_profile(spec, &self.profile())
    }
}
