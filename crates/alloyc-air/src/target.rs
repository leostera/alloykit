use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetEngine {
    V8,
    Jsc,
    SpiderMonkey,
    GraalJs,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StringDispatchMode {
    Native,
    NullProtoIntSwitch,
    MapIntSwitch,
}

/// Preferred sparse-array hole check operator for a JS engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArrayHoleCheck {
    In,
    HasOwn,
}

/// Preferred `for (const [k, v] of Object.entries(o))` lowering strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObjectEntriesLoop {
    ForIn,
    KeysIndexed,
}

/// High-level optimization preset controlling size vs throughput trade-offs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OptimizePreset {
    #[default]
    Balanced,
    Size,
    Speed,
}

impl OptimizePreset {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "balanced" | "default" => Some(Self::Balanced),
            "size" | "small" | "min" | "os" | "oz" => Some(Self::Size),
            "speed" | "fast" | "perf" | "o3" => Some(Self::Speed),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Size => "size",
            Self::Speed => "speed",
        }
    }
}

/// Target profile mirroring `@alloykit/core`'s AIR Target Triples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TargetProfile {
    pub triple: &'static str,
    pub engine: TargetEngine,
    pub optimize: OptimizePreset,
    pub string_dispatch_mode: StringDispatchMode,
    pub string_dispatch_threshold: usize,
    pub auto_free_min_bytes: usize,
    pub omit_transfer_feature_check: bool,
    pub pre_await_drop: bool,
    pub use_fast_json_response: bool,
    pub prefer_native_web_fast_paths: bool,
    pub disallow_dynamic_codegen: bool,
    pub inline_bytecode_budget: usize,
    pub array_hole_check: ArrayHoleCheck,
    pub object_entries_loop: ObjectEntriesLoop,
    pub prefer_new_array_collect: bool,
    /// LLVM-style TargetTransformInfo (TTI) engine-calibrated optimization knobs:
    pub fuse_join: bool,
    pub contify_non_recursive_closures: bool,
    pub uncurry_small_direct: bool,
    pub prefer_bitop_floor: bool,
    pub enable_prefix_charcode_trie: bool,
    pub ctx_scalarize_allow_undef_pad: bool,
    pub mono_shape_max_pad_fields: usize,
    /// Max constant string Set/Map size to inline into `===`/ternary chains (V8: 2, JSC: 4).
    pub small_string_set_inline_max: usize,
    /// Max constant number Set size to inline into `===` chains (universal: 8).
    pub small_number_set_inline_max: usize,
    /// Hoist non-escaping read-only pure-const array literals to module RODATA (JSC win; V8 neutral).
    pub prefer_rodata_array_hoist: bool,
    /// Memory-reduction TTI knobs (calibrated across Bun 1.4.5, Node v26, Deno 2.9, workerd):
    /// Null dead `async` function parameters before `await` (UNIVERSAL win: -99% heap even after 3k JIT warmups!).
    pub pre_await_drop_params: bool,
    /// Minimum byte size for lazy memoized top-level static object/array literals (`0` disables).
    pub lazy_rodata_min_bytes: usize,
    /// Emit `JSON.parse('...')` inside lazy RODATA getter (true on JSC: -74.8% heap / 5.9x boot; false on V8: `lazy_lit` saves 6.8 MB on 20-iso workerd).
    pub lazy_rodata_use_json_parse: bool,
    /// Rewrite non-enumerated `delete obj.prop;` to `obj.prop = void 0;` (true on V8: 5.9x less RAM / 4.5x-5.2x CPU; false on JSC).
    pub enable_delete_to_undef: bool,
    /// Engine `SlicedString` parent-pinning minimum slice length (V8: 13, JSC: 3).
    pub string_slice_pin_min_len: usize,
    /// Lower `TextEncoder.encode(s)` to hoisted scratch `.encodeInto(s, buf)` (workerd & Bun ONLY; 2.0-2.6x regression on Node/Deno!).
    pub prefer_text_encoder_encode_into: bool,
    /// Coalesce repeated optional-chain properties inside object/array literals into a ternary
    /// (V8 neutral/win; 1.90x slower on JSC/Bun per Audit #17 R2).
    pub coalesce_opt_chain_literals: bool,
    /// Lower `new TextEncoder().encode(s).byteLength` to `Buffer.byteLength(s, "utf8")`
    /// when `Buffer` is unshadowed (true on Node & Bun: 9.0x V8 / 5.8x JSC per Audit #17 R3).
    pub prefer_buffer_byte_length: bool,
}

pub const CLOUDFLARE_WORKERD_V8: TargetProfile = TargetProfile {
    triple: "cloudflare-workerd-v8",
    engine: TargetEngine::V8,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 4096,
    omit_transfer_feature_check: true,
    pre_await_drop: true,
    use_fast_json_response: true,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: true,
    inline_bytecode_budget: 100,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::KeysIndexed,
    prefer_new_array_collect: true,
    fuse_join: true,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: true,
    ctx_scalarize_allow_undef_pad: true,
    mono_shape_max_pad_fields: 3,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 2048,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: true,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: true,
    coalesce_opt_chain_literals: true,
    prefer_buffer_byte_length: false,
};

pub const GOOGLE_CHROMIUM_V8: TargetProfile = TargetProfile {
    triple: "google-chromium-v8",
    engine: TargetEngine::V8,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 4096,
    omit_transfer_feature_check: false,
    pre_await_drop: true,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 100,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::KeysIndexed,
    prefer_new_array_collect: true,
    fuse_join: true,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: true,
    ctx_scalarize_allow_undef_pad: true,
    mono_shape_max_pad_fields: 3,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 4096,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: true,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: true,
    prefer_buffer_byte_length: false,
};

pub const NODEJS_NODE_V8: TargetProfile = TargetProfile {
    triple: "nodejs-node-v8",
    engine: TargetEngine::V8,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 4096,
    omit_transfer_feature_check: false,
    pre_await_drop: true,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 100,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::KeysIndexed,
    prefer_new_array_collect: true,
    fuse_join: true,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: true,
    ctx_scalarize_allow_undef_pad: true,
    mono_shape_max_pad_fields: 3,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 2048,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: true,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: true,
    prefer_buffer_byte_length: true,
};

pub const OVEN_BUN_JSC: TargetProfile = TargetProfile {
    triple: "oven-bun-jsc",
    engine: TargetEngine::Jsc,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::Native,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 8192,
    omit_transfer_feature_check: true,
    pre_await_drop: false,
    use_fast_json_response: true,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 700,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::ForIn,
    prefer_new_array_collect: true,
    fuse_join: false,
    contify_non_recursive_closures: true,
    uncurry_small_direct: true,
    prefer_bitop_floor: true,
    enable_prefix_charcode_trie: false,
    ctx_scalarize_allow_undef_pad: false,
    mono_shape_max_pad_fields: 0,
    small_string_set_inline_max: 4,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: true,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 2048,
    lazy_rodata_use_json_parse: true,
    enable_delete_to_undef: false,
    string_slice_pin_min_len: 3,
    prefer_text_encoder_encode_into: true,
    coalesce_opt_chain_literals: false,
    prefer_buffer_byte_length: true,
};

pub const APPLE_WEBKIT_JSC: TargetProfile = TargetProfile {
    triple: "apple-webkit-jsc",
    engine: TargetEngine::Jsc,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::Native,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 8192,
    omit_transfer_feature_check: false,
    pre_await_drop: false,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 700,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::ForIn,
    prefer_new_array_collect: true,
    fuse_join: false,
    contify_non_recursive_closures: true,
    uncurry_small_direct: true,
    prefer_bitop_floor: true,
    enable_prefix_charcode_trie: false,
    ctx_scalarize_allow_undef_pad: false,
    mono_shape_max_pad_fields: 0,
    small_string_set_inline_max: 4,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: true,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 4096,
    lazy_rodata_use_json_parse: true,
    enable_delete_to_undef: false,
    string_slice_pin_min_len: 3,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: false,
    prefer_buffer_byte_length: false,
};

pub const MOZILLA_FIREFOX_SPIDERMONKEY: TargetProfile = TargetProfile {
    triple: "mozilla-firefox-spidermonkey",
    engine: TargetEngine::SpiderMonkey,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 12,
    auto_free_min_bytes: 8192,
    omit_transfer_feature_check: false,
    pre_await_drop: false,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: true,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 140,
    array_hole_check: ArrayHoleCheck::HasOwn,
    object_entries_loop: ObjectEntriesLoop::KeysIndexed,
    prefer_new_array_collect: true,
    fuse_join: false,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: false,
    ctx_scalarize_allow_undef_pad: false,
    mono_shape_max_pad_fields: 0,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 4096,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: false,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: false,
    prefer_buffer_byte_length: false,
};

pub const ORACLE_GRAALJS: TargetProfile = TargetProfile {
    triple: "oracle-graaljs",
    engine: TargetEngine::GraalJs,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 12,
    auto_free_min_bytes: 8192,
    omit_transfer_feature_check: false,
    pre_await_drop: false,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: false,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 140,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::ForIn,
    prefer_new_array_collect: true,
    fuse_join: false,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: false,
    ctx_scalarize_allow_undef_pad: false,
    mono_shape_max_pad_fields: 0,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 4096,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: false,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: false,
    prefer_buffer_byte_length: false,
};

pub const GENERIC_ES_ANY: TargetProfile = TargetProfile {
    triple: "generic-es-any",
    engine: TargetEngine::Any,
    optimize: OptimizePreset::Balanced,
    string_dispatch_mode: StringDispatchMode::Native,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 4096,
    omit_transfer_feature_check: false,
    pre_await_drop: false,
    use_fast_json_response: false,
    prefer_native_web_fast_paths: false,
    disallow_dynamic_codegen: false,
    inline_bytecode_budget: 100,
    array_hole_check: ArrayHoleCheck::In,
    object_entries_loop: ObjectEntriesLoop::ForIn,
    prefer_new_array_collect: true,
    fuse_join: false,
    contify_non_recursive_closures: false,
    uncurry_small_direct: false,
    prefer_bitop_floor: false,
    enable_prefix_charcode_trie: false,
    ctx_scalarize_allow_undef_pad: false,
    mono_shape_max_pad_fields: 0,
    small_string_set_inline_max: 2,
    small_number_set_inline_max: 8,
    prefer_rodata_array_hoist: false,
    pre_await_drop_params: true,
    lazy_rodata_min_bytes: 2048,
    lazy_rodata_use_json_parse: false,
    enable_delete_to_undef: false,
    string_slice_pin_min_len: 13,
    prefer_text_encoder_encode_into: false,
    coalesce_opt_chain_literals: false,
    prefer_buffer_byte_length: false,
};

impl TargetProfile {
    /// Return a copy of this target profile calibrated for the requested optimization preset.
    pub const fn with_optimize(mut self, preset: OptimizePreset) -> Self {
        self.optimize = preset;
        match preset {
            OptimizePreset::Balanced => {}
            OptimizePreset::Size => {
                // Avoid emitting hoisted Map/switch boilerplate for small string switches.
                if self.string_dispatch_threshold < 20 {
                    self.string_dispatch_threshold = 20;
                }
            }
            OptimizePreset::Speed => {
                // Allow slightly earlier jump-table lowering on V8/JSC for hot dispatch.
                if self.string_dispatch_threshold > 8 {
                    self.string_dispatch_threshold = 8;
                }
            }
        }
        self
    }

    /// True when opportunistic zero-adapter generic passes must never regress compressed
    /// output size: always under `OptimizePreset::Size`, never under `OptimizePreset::Speed`,
    /// and under `OptimizePreset::Balanced` strictly on browser & portable network-delivery
    /// targets (`google-chromium-v8`, `apple-webkit-jsc`, `mozilla-firefox-spidermonkey`,
    /// `generic-es-any`), keeping Worker (`cloudflare-workerd-v8`) and CLI/Server
    /// (`nodejs-node-v8`, `oven-bun-jsc`, `oracle-graaljs`) targets distinct.
    pub fn enforce_generic_gzip_budget(&self) -> bool {
        match self.optimize {
            OptimizePreset::Size => true,
            OptimizePreset::Speed => false,
            OptimizePreset::Balanced => matches!(
                self.triple,
                "google-chromium-v8"
                    | "apple-webkit-jsc"
                    | "mozilla-firefox-spidermonkey"
                    | "generic-es-any"
            ),
        }
    }
}

/// Resolve any canonical `<vendor>-<runtime>-<engine>` AIR target triple or short alias.
pub fn resolve_target_profile(input: &str) -> Option<TargetProfile> {
    match input.trim().to_ascii_lowercase().as_str() {
        "cloudflare-workerd-v8" | "workerd" | "cloudflare" | "cf" => Some(CLOUDFLARE_WORKERD_V8),
        "google-chromium-v8" | "chromium" | "chrome" | "v8" => Some(GOOGLE_CHROMIUM_V8),
        "nodejs-node-v8" | "node" | "nodejs" => Some(NODEJS_NODE_V8),
        "oven-bun-jsc" | "bun" | "jsc" => Some(OVEN_BUN_JSC),
        "apple-webkit-jsc" | "webkit" | "safari" => Some(APPLE_WEBKIT_JSC),
        "mozilla-firefox-spidermonkey" | "firefox" | "spidermonkey" | "sm" => {
            Some(MOZILLA_FIREFOX_SPIDERMONKEY)
        }
        "oracle-graaljs" | "graaljs" | "graal" => Some(ORACLE_GRAALJS),
        "generic-es-any" | "generic" | "any" => Some(GENERIC_ES_ANY),
        _ => None,
    }
}
